use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local, NaiveDate};
use eframe::egui;

use crate::auth::{self, Account, CredentialStore, Provider};
use crate::cache::{self, AccountCache, CacheWriter};
use crate::config::Config;
use crate::filter::{self, BlockedMatcher, DeleteFilter, Search};
use crate::mail::InboxSync;
use crate::model::Message;
use crate::ollama::{self, AiCommand, AiEvent, AiHandle, JobId};
use crate::rules::{CompiledRules, Field, Verdict};
use crate::theme;
use crate::worker::{self, AccountInfo, BodyTarget, CmdId, Command, Event, WorkerHandle};

/// Auto-refresh choices offered in the toolbar, in minutes (0 = off).
const AUTO_REFRESH_CHOICES: [u32; 5] = [0, 1, 5, 15, 30];

/// How long a toast stays on screen before it disappears.
const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// Height of one row in the message list.
const ROW_HEIGHT: f32 = 66.0;

/// Width reserved at the right edge of a row for its selection checkbox.
const CHECK_WIDTH: f32 = 28.0;

/// The "All accounts" view shows at most this many of the newest INBOX emails per account.
const ALL_ACCOUNTS_PAGE: u32 = 50;

/// Identifies a message across accounts: IMAP UIDs are only unique within one.
type MsgKey = (String, u32);

fn key(m: &Message) -> MsgKey {
    (m.account.clone(), m.uid)
}
/// Where users register the Microsoft app whose client ID Outlook sign-in needs.
const ENTRA_APP_REGISTRATIONS_URL: &str = "https://entra.microsoft.com/#view/Microsoft_AAD_RegisteredApps/ApplicationsListBlade";

/// A Microsoft client ID is a GUID: 8-4-4-4-12 hex digits.
fn is_client_id(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(p, n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthState {
    /// Checking for stored accounts at startup.
    Checking,
    SignedOut,
    /// `accounts` are the signed-in addresses; `active` is the one whose INBOX is shown.
    SignedIn { accounts: Vec<AccountInfo>, active: String, store: CredentialStore },
}

pub struct GatekeepApp {
    config: Config,
    worker: WorkerHandle,
    auth: AuthState,
    /// True while the sign-in form is verifying an account.
    signing_in: bool,
    /// Which provider the sign-in form is for.
    login_provider: Provider,
    /// Microsoft sign-in in progress: the code to enter, and where.
    device_code: Option<(String, String)>,
    /// True when the sign-in form is open to add another account to a signed-in session.
    adding_account: bool,
    /// Notices in the bottom-right corner: info (e.g. "Moved 12 emails to Trash") and errors.
    toasts: Vec<Toast>,
    /// Commands sent to the worker that haven't finished yet.
    in_flight: usize,
    /// A finished command asked for a refresh. It runs once the queue is empty,
    /// so a batch of deletes triggers one refresh instead of one per job.
    refresh_when_idle: bool,
    /// What the worker is doing, for the toolbar.
    status: &'static str,
    /// The blocked-mail cleanup, while it is queued or running. The whole UI is
    /// locked behind a progress window until it finishes.
    sweep: Option<Sweep>,
    /// The "delete all email" confirmation, while it is open.
    wipe: Option<WipeConfirm>,
    delete: DeleteDialog,
    blocked: BlockedDialog,
    /// Login form fields. The password is cleared as soon as it is submitted.
    login_email: String,
    login_password: String,
    /// Microsoft app client ID for Outlook sign-in, typed in the form. Pre-filled
    /// from an already signed-in Outlook account; nothing is read from build
    /// settings or config files.
    login_client_id: String,
    /// Showing the combined INBOX of every account instead of the active one.
    all_accounts: bool,
    inbox: Inbox,
    /// Per-account in-memory inbox caches (backed by disk cache) for instant
    /// startup and 0ms account switching.
    account_caches: HashMap<String, AccountCache>,
    cache_writer: CacheWriter,
    /// Messages with an in-flight on-demand body fetch.
    body_requested: HashSet<MsgKey>,
    /// Pre-normalized block-list lookup (rebuilt only when `config.blocked_senders` changes).
    blocked_matcher: BlockedMatcher,
    /// Pre-compiled rules (rebuilt only when `config.rules` changes).
    compiled_rules: CompiledRules,
    /// True if any enabled rule inspects message bodies.
    has_body_rules: bool,
    ai: Ai,
}

/// Summaries, the inbox report, and the Ollama settings window.
struct Ai {
    /// Ollama runs on its own thread, so these never wait behind mail commands.
    handle: AiHandle,
    last_job: JobId,
    summaries: HashMap<MsgKey, AiText>,
    report: Option<Report>,
    report_open: bool,
    settings_open: bool,
    /// Installed models from the last check, or why it failed.
    models: Option<Result<Vec<String>, String>>,
    checking_models: bool,
}

impl Ai {
    fn text_mut(&mut self, job: JobId) -> Option<&mut AiText> {
        if let Some(r) = self.report.as_mut().filter(|r| r.ai.job == job) {
            return Some(&mut r.ai);
        }
        self.summaries.values_mut().find(|t| t.job == job)
    }
}

/// What the model is writing or wrote: one email's summary, or the report.
struct AiText {
    job: JobId,
    /// The model writing it, once Ollama has started.
    model: String,
    text: String,
    /// Pre-tidied copy of `text` for rendering without per-frame allocations.
    tidied: String,
    state: AiState,
}

#[derive(PartialEq, Eq)]
enum AiState {
    /// Queued, or Ollama is loading the model.
    Waiting,
    Writing,
    Done,
    Stopped,
    Failed(String),
}

impl AiText {
    fn new(job: JobId) -> Self {
        Self {
            job,
            model: String::new(),
            text: String::new(),
            tidied: String::new(),
            state: AiState::Waiting,
        }
    }

    fn push_chunk(&mut self, chunk: &str) {
        self.text.push_str(chunk);
        self.tidied = ollama::tidy(&self.text);
    }

    fn active(&self) -> bool {
        matches!(self.state, AiState::Waiting | AiState::Writing)
    }
}

/// The report on every email listed when it was asked for.
struct Report {
    ai: AiText,
    /// The emails listed at the time, newest first.
    keys: Vec<MsgKey>,
    /// How many of them (the newest) fit in the model's context, once it started.
    covered: Option<usize>,
}

/// The fetched INBOX and what the user is looking at.
#[derive(Default)]
struct Inbox {
    /// Newest first.
    messages: Vec<Message>,
    /// `verdicts[i]` is the rule verdict for `messages[i]`.
    verdicts: Vec<Verdict>,
    /// Cached indices of visible (non-hidden) messages, updated on `messages_changed`.
    visible: Vec<usize>,
    /// O(1) lookup from `(account, uid)` to index in `messages`.
    index: HashMap<MsgKey, usize>,
    /// Cached count of distinct accounts represented in `messages`.
    account_count: usize,
    /// The selected message.
    selected: Option<MsgKey>,
    /// The messages ticked for a bulk delete.
    checked: HashSet<MsgKey>,
    /// Number of messages in the INBOX on the server (single-account view only).
    total: usize,
    /// Server UIDVALIDITY for the active single-account view.
    uid_validity: Option<u32>,
    /// When the last refresh finished (wall clock for display, monotonic for auto-refresh).
    updated: Option<(DateTime<Local>, Instant)>,
}

impl Inbox {
    /// Cached indices of the messages shown in the list (not hidden by a rule), newest first.
    fn visible(&self) -> &[usize] {
        &self.visible
    }

    fn find(&self, k: &MsgKey) -> Option<usize> {
        self.index.get(k).copied()
    }

    /// Accounts that have messages loaded.
    fn account_count(&self) -> usize {
        self.account_count
    }
}

/// The "Delete emails" window.
#[derive(Default)]
struct DeleteDialog {
    open: bool,
    /// The account searched and trashed in.
    account: String,
    filter: DeleteFilter,
    /// Last search result; only valid while its query equals the current one.
    result: Option<SearchResult>,
}

struct SearchResult {
    search: Search,
    count: usize,
    sample: Vec<Message>,
}

/// Progress of a long-running job that locks the UI (blocked-mail cleanup,
/// deleting the whole account).
struct Sweep {
    job_id: CmdId,
    title: String,
    /// Footnote under the progress bar.
    note: String,
    fraction: f32,
    text: String,
}

/// The "delete all email" confirmation: the account, and what the user has typed.
struct WipeConfirm {
    account: String,
    typed: String,
}

/// The "Blocked senders" window and the block confirmation.
#[derive(Default)]
struct BlockedDialog {
    open: bool,
    /// Filter text for the list of blocked senders.
    search: String,
    input: String,
    input_error: Option<&'static str>,
    /// Sender waiting for the user to confirm blocking.
    confirm: Option<String>,
    /// Cached filtered/sorted view of `config.blocked_senders`.
    cached_query: String,
    cached_revision: u64,
    cached_emails: Vec<(usize, String)>,
    cached_domains: Vec<(usize, String)>,
    revision: u64,
}

/// Something the user asked for in the reading pane.
enum PaneAction {
    Trash(MsgKey),
    /// Trash every email from this address (second) in this account (first) right away.
    DeleteFrom(String, String),
    /// Open the "Delete emails" window for this account (first), pre-filled with this address.
    ReviewFrom(String, String),
    Block(String),
    Summarize(MsgKey),
    StopAi(JobId),
    AiSettings,
}

impl GatekeepApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (config, config_err) = Config::load();
        theme::install(&cc.egui_ctx);
        cc.egui_ctx.set_theme(match config.theme {
            crate::config::ThemeChoice::System => egui::ThemePreference::System,
            crate::config::ThemeChoice::Light => egui::ThemePreference::Light,
            crate::config::ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        let worker = worker::spawn(cc.egui_ctx.clone());
        let all_accounts = config.show_all_accounts;
        let blocked_matcher = BlockedMatcher::new(&config.blocked_senders);
        let compiled_rules = CompiledRules::compile(&config.rules);
        let has_body_rules = config.rules.iter().any(|r| r.enabled && r.field == Field::Body && !r.pattern.trim().is_empty());
        worker.send(Command::Restore { prefer: config.last_account.clone() });
        Self {
            config,
            worker,
            auth: AuthState::Checking,
            signing_in: false,
            login_provider: Provider::Gmail,
            device_code: None,
            adding_account: false,
            toasts: config_err.into_iter().map(|m| Toast::error(m, None)).collect(),
            in_flight: 1,
            refresh_when_idle: false,
            status: "Loading accounts…",
            sweep: None,
            wipe: None,
            delete: DeleteDialog::default(),
            blocked: BlockedDialog::default(),
            login_email: String::new(),
            login_password: String::new(),
            login_client_id: String::new(),
            all_accounts,
            inbox: Inbox::default(),
            account_caches: HashMap::new(),
            cache_writer: CacheWriter::spawn(),
            body_requested: HashSet::new(),
            blocked_matcher,
            compiled_rules,
            has_body_rules,
            ai: Ai {
                handle: ollama::spawn(cc.egui_ctx.clone()),
                last_job: 0,
                summaries: HashMap::new(),
                report: None,
                report_open: false,
                settings_open: false,
                models: None,
                checking_models: false,
            },
        }
    }

    fn busy(&self) -> bool {
        self.in_flight > 0
    }

    /// Address of the account whose INBOX is shown, if signed in.
    fn active_email(&self) -> Option<&str> {
        match &self.auth {
            AuthState::SignedIn { active, .. } => Some(active.as_str()),
            _ => None,
        }
    }

    /// Provider of a signed-in account.
    fn provider_of(&self, email: &str) -> Provider {
        match &self.auth {
            AuthState::SignedIn { accounts, .. } => accounts
                .iter()
                .find(|a| a.email == email)
                .map_or(Provider::Gmail, |a| a.provider),
            _ => Provider::Gmail,
        }
    }

    /// The toolbar text while busy: what the worker is doing, plus how many
    /// commands are waiting in the queue when there is more than one.
    fn status_label(&self) -> String {
        match self.in_flight {
            0 | 1 => self.status.to_owned(),
            n => format!("{} · {n} in queue", self.status),
        }
    }

    fn send(&mut self, cmd: Command, status: &'static str) -> CmdId {
        self.in_flight += 1;
        self.status = status;
        self.worker.send(cmd)
    }

    /// Fetch new INBOX mail for the current view, optionally sweeping blocked
    /// senders in every account afterwards.
    fn refresh(&mut self) {
        self.refresh_with_blocked(true);
    }

    fn refresh_with_blocked(&mut self, run_blocked: bool) {
        let blocked = self.config.blocked_senders.clone();
        if self.all_accounts {
            let mut by_acc: HashMap<&str, Vec<u32>> = HashMap::new();
            for m in &self.inbox.messages {
                by_acc.entry(m.account.as_str()).or_default().push(m.uid);
            }
            let known: Vec<(String, Vec<u32>, Option<u32>)> = by_acc
                .into_iter()
                .map(|(acc, uids)| {
                    let uv = self.account_caches.get(acc).and_then(|c| c.uid_validity);
                    (acc.to_owned(), uids, uv)
                })
                .collect();
            self.send(
                Command::SyncAll {
                    known,
                    page: ALL_ACCOUNTS_PAGE,
                    blocked,
                    run_blocked,
                },
                "Refreshing all accounts…",
            );
        } else {
            let known = self.inbox.messages.iter().map(|m| m.uid).collect();
            let uid_validity = self.inbox.uid_validity;
            self.send(
                Command::Sync {
                    known,
                    uid_validity,
                    page: self.config.page_size,
                    blocked,
                    run_blocked,
                },
                "Refreshing…",
            );
        }
    }

    fn load_older(&mut self) {
        if let Some(oldest) = self.inbox.messages.iter().map(|m| m.uid).min() {
            let page = self.config.page_size;
            self.send(Command::LoadOlder { oldest, page }, "Loading older mail…");
        }
    }

    /// Populate `self.inbox` immediately from in-memory/disk caches for the current view.
    fn load_view_from_cache(&mut self) {
        self.inbox = Inbox::default();
        self.body_requested.clear();
        if self.all_accounts {
            let emails: Vec<String> = match &self.auth {
                AuthState::SignedIn { accounts, .. } => accounts.iter().map(|a| a.email.clone()).collect(),
                _ => Vec::new(),
            };
            for email in emails {
                if let Some(cached) = self.account_caches.get(&email) {
                    let mut msgs = cached.messages.clone();
                    msgs.truncate(ALL_ACCOUNTS_PAGE as usize);
                    self.inbox.messages.extend(msgs);
                }
            }
        } else if let Some(active) = self.active_email().map(str::to_owned)
            && let Some(cached) = self.account_caches.get(&active)
        {
            self.inbox.messages = cached.messages.clone();
            self.inbox.total = cached.total;
            self.inbox.uid_validity = cached.uid_validity;
        }
        self.messages_changed();
        self.schedule_prefetch_visible();
    }

    /// Merge an [`InboxSync`] into `account`'s cache and persist it asynchronously.
    fn update_account_cache_from_sync(&mut self, account: &str, sync: &InboxSync) {
        let entry = self
            .account_caches
            .entry(account.to_owned())
            .or_insert_with(|| AccountCache::new(account.to_owned(), sync.uid_validity, sync.total, Vec::new()));

        // Preserve any already-fetched bodies when a sync replaces the list.
        let mut preserved_bodies: HashMap<u32, (String, String)> = HashMap::new();
        if sync.replace {
            for m in &entry.messages {
                if m.body_loaded {
                    preserved_bodies.insert(m.uid, (m.body.clone(), m.snippet.clone()));
                }
            }
            entry.messages = sync.new.clone();
            for m in &mut entry.messages {
                if let Some((body, snippet)) = preserved_bodies.remove(&m.uid) {
                    m.body = body;
                    m.snippet = snippet;
                    m.body_loaded = true;
                }
            }
        } else {
            let removed: HashSet<u32> = sync.removed.iter().copied().collect();
            entry.messages.retain(|m| !removed.contains(&m.uid));
            if !sync.unread.is_empty() {
                let unread_map: HashMap<u32, bool> = sync.unread.iter().copied().collect();
                for m in &mut entry.messages {
                    if let Some(&u) = unread_map.get(&m.uid) {
                        m.unread = u;
                    }
                }
            }
            entry.messages.extend(sync.new.iter().cloned());
        }
        entry.messages.sort_by_key(|m| std::cmp::Reverse(m.date));
        entry.messages.dedup_by(|a, b| a.uid == b.uid);
        entry.total = sync.total;
        entry.uid_validity = sync.uid_validity;

        let snapshot = AccountCache::new(
            account.to_owned(),
            entry.uid_validity,
            entry.total,
            entry.messages.clone(),
        );
        self.cache_writer.save(snapshot);
    }

    /// Persist the current in-memory cache for `account` asynchronously.
    fn persist_account_cache(&self, account: &str) {
        if let Some(entry) = self.account_caches.get(account) {
            let snapshot = AccountCache::new(
                account.to_owned(),
                entry.uid_validity,
                entry.total,
                entry.messages.clone(),
            );
            self.cache_writer.save(snapshot);
        }
    }

    /// Queue low-priority background body fetches for unloaded messages in an account.
    fn schedule_prefetch_for(&self, account: &str, messages: &[Message]) {
        let targets: Vec<BodyTarget> = messages
            .iter()
            .filter(|m| !m.body_loaded && m.account == account)
            .map(|m| (m.uid, m.body_part.clone(), m.size))
            .collect();
        if !targets.is_empty() {
            self.worker.send_untracked(Command::PrefetchBodies {
                account: account.to_owned(),
                targets,
            });
        }
    }

    /// Queue low-priority background body fetches for any unloaded messages currently shown.
    fn schedule_prefetch_visible(&self) {
        let mut by_acc: HashMap<&str, Vec<BodyTarget>> = HashMap::new();
        for m in &self.inbox.messages {
            if !m.body_loaded {
                by_acc
                    .entry(m.account.as_str())
                    .or_default()
                    .push((m.uid, m.body_part.clone(), m.size));
            }
        }
        for (account, targets) in by_acc {
            self.worker.send_untracked(Command::PrefetchBodies {
                account: account.to_owned(),
                targets,
            });
        }
    }

    /// Immediately fetch the body of the selected message if it hasn't loaded yet.
    fn ensure_selected_body(&mut self) {
        let Some(k) = self.inbox.selected.clone() else { return };
        let Some(i) = self.inbox.find(&k) else { return };
        let msg = &self.inbox.messages[i];
        if msg.body_loaded || self.body_requested.contains(&k) {
            return;
        }
        self.body_requested.insert(k);
        self.worker.send_untracked(Command::FetchBodyNow {
            account: msg.account.clone(),
            targets: vec![(msg.uid, msg.body_part.clone(), msg.size)],
        });
    }

    fn apply_sync(&mut self, account: &str, sync: InboxSync) {
        self.update_account_cache_from_sync(account, &sync);
        let shown = !self.all_accounts && self.active_email() == Some(account);
        if shown {
            if let Some(cached) = self.account_caches.get(account) {
                self.inbox.messages = cached.messages.clone();
                self.inbox.total = cached.total;
                self.inbox.uid_validity = cached.uid_validity;
            }
            self.inbox.updated = Some((Local::now(), Instant::now()));
            self.messages_changed();
            self.ensure_selected_body();
            self.schedule_prefetch_for(account, &self.inbox.messages);
        }
    }

    /// Merge one account's part of the combined view, keeping its newest
    /// [`ALL_ACCOUNTS_PAGE`] messages.
    fn apply_sync_all(&mut self, account: &str, sync: InboxSync) {
        self.update_account_cache_from_sync(account, &sync);
        if !self.all_accounts {
            return;
        }
        self.inbox.messages.retain(|m| m.account != account);
        if let Some(cached) = self.account_caches.get(account) {
            let mut msgs = cached.messages.clone();
            msgs.truncate(ALL_ACCOUNTS_PAGE as usize);
            self.inbox.messages.extend(msgs);
        }
        self.inbox.updated = Some((Local::now(), Instant::now()));
        self.messages_changed();
        self.ensure_selected_body();
        self.schedule_prefetch_for(account, &self.inbox.messages);
    }

    fn apply_bodies_loaded(&mut self, account: &str, bodies: Vec<(u32, String, String)>) {
        if bodies.is_empty() {
            return;
        }
        let mut by_uid: HashMap<u32, (String, String)> = HashMap::with_capacity(bodies.len());
        for (uid, body, snippet) in bodies {
            self.body_requested.remove(&(account.to_owned(), uid));
            by_uid.insert(uid, (body, snippet));
        }

        // Update the account cache and schedule an async coalesced disk save.
        if let Some(cached) = self.account_caches.get_mut(account) {
            let mut changed = false;
            for m in &mut cached.messages {
                if let Some((body, snippet)) = by_uid.get(&m.uid) {
                    m.body = body.clone();
                    m.snippet = snippet.clone();
                    m.body_loaded = true;
                    changed = true;
                }
            }
            if changed {
                self.persist_account_cache(account);
            }
        }

        // Update currently visible inbox messages in O(K) using the index map.
        let mut need_verdict_refresh = false;
        for (uid, (body, snippet)) in by_uid {
            let k = (account.to_owned(), uid);
            if let Some(i) = self.inbox.find(&k) {
                let m = &mut self.inbox.messages[i];
                m.body = body;
                m.snippet = snippet;
                m.body_loaded = true;
                if self.has_body_rules {
                    self.inbox.verdicts[i] = self.compiled_rules.evaluate(m);
                    need_verdict_refresh = true;
                }
            }
        }
        if need_verdict_refresh {
            self.inbox.visible = (0..self.inbox.messages.len())
                .filter(|&i| !self.inbox.verdicts[i].hidden)
                .collect();
        }
    }

    /// Re-sort, re-run the rules, rebuild cached indices, and drop a selection that no longer exists.
    fn messages_changed(&mut self) {
        let inbox = &mut self.inbox;
        inbox.messages.sort_by_key(|m| std::cmp::Reverse(m.date));
        inbox.messages.dedup_by(|a, b| a.uid == b.uid && a.account == b.account);
        inbox.verdicts = inbox
            .messages
            .iter()
            .map(|m| self.compiled_rules.evaluate(m))
            .collect();
        inbox.visible = (0..inbox.messages.len())
            .filter(|&i| !inbox.verdicts[i].hidden)
            .collect();
        inbox.index.clear();
        inbox.index.reserve(inbox.messages.len());
        let mut accounts: HashSet<&str> = HashSet::new();
        for (i, m) in inbox.messages.iter().enumerate() {
            inbox.index.insert((m.account.clone(), m.uid), i);
            accounts.insert(m.account.as_str());
        }
        inbox.account_count = accounts.len();

        if let Some(sel) = &inbox.selected
            && !inbox.index.contains_key(sel)
        {
            inbox.selected = None;
        }
        inbox.checked.retain(|k| inbox.index.contains_key(k));
        let ai = &mut self.ai;
        ai.summaries.retain(|k, t| {
            let keep = inbox.index.contains_key(k);
            if !keep && t.active() {
                ai.handle.stop(t.job);
            }
            keep
        });
    }

    /// Queue a request to Ollama with the current settings.
    fn generate(&mut self, task: ollama::Task) -> JobId {
        self.ai.last_job += 1;
        let job = self.ai.last_job;
        let o = &self.config.ollama;
        self.ai.handle.send(AiCommand::Generate {
            job,
            url: o.url.clone(),
            model: o.model.clone(),
            task,
        });
        job
    }

    /// Summarize one email, replacing any earlier summary of it.
    fn summarize(&mut self, k: MsgKey) {
        let Some(i) = self.inbox.find(&k) else { return };
        if let Some(old) = self.ai.summaries.get(&k).filter(|t| t.active()) {
            self.ai.handle.stop(old.job);
        }
        let job = self.generate(ollama::Task::Summary(self.inbox.messages[i].clone()));
        self.ai.summaries.insert(k, AiText::new(job));
    }

    /// Write a report on every email in the list, reusing finished summaries.
    fn start_report(&mut self) {
        if let Some(old) = self.ai.report.as_ref().filter(|r| r.ai.active()) {
            self.ai.handle.stop(old.ai.job);
        }
        let visible = self.inbox.visible();
        if visible.is_empty() {
            return;
        }
        let items: Vec<(Message, Option<String>)> = visible
            .iter()
            .map(|&i| {
                let m = &self.inbox.messages[i];
                let summary = self.ai.summaries.get(&key(m)).filter(|t| t.state == AiState::Done);
                (m.clone(), summary.map(|t| t.text.clone()))
            })
            .collect();
        let keys = visible.iter().map(|&i| key(&self.inbox.messages[i])).collect();
        let job = self.generate(ollama::Task::Report(items));
        self.ai.report = Some(Report { ai: AiText::new(job), keys, covered: None });
        self.ai.report_open = true;
    }

    fn stop_ai(&mut self, job: JobId) {
        self.ai.handle.stop(job);
        if let Some(t) = self.ai.text_mut(job) {
            t.state = AiState::Stopped;
        }
    }

    fn open_ai_settings(&mut self) {
        self.ai.settings_open = true;
        self.check_models();
    }

    fn check_models(&mut self) {
        self.ai.checking_models = true;
        self.ai.handle.send(AiCommand::ListModels { url: self.config.ollama.url.clone() });
    }

    fn drain_ai_events(&mut self) {
        while let Ok(event) = self.ai.handle.rx.try_recv() {
            match event {
                AiEvent::Models(models) => {
                    self.ai.checking_models = false;
                    self.ai.models = Some(models);
                }
                AiEvent::Started { job, model, covered } => {
                    if let Some(r) = self.ai.report.as_mut().filter(|r| r.ai.job == job) {
                        r.covered = covered;
                    }
                    if let Some(t) = self.ai.text_mut(job)
                        && t.state == AiState::Waiting
                    {
                        t.model = model;
                        t.state = AiState::Writing;
                    }
                }
                AiEvent::Chunk { job, text } => {
                    if let Some(t) = self.ai.text_mut(job)
                        && t.state == AiState::Writing
                    {
                        t.push_chunk(&text);
                    }
                }
                AiEvent::Finished { job, error } => {
                    if let Some(t) = self.ai.text_mut(job)
                        && t.active()
                    {
                        t.state = match error {
                            Some(e) => AiState::Failed(e),
                            None => AiState::Done,
                        };
                    }
                }
            }
        }
    }

    /// Move one INBOX message to Trash and select the next one in the view.
    fn trash_message(&mut self, k: MsgKey) {
        if self.inbox.selected.as_ref() == Some(&k) {
            let visible = self.inbox.visible();
            let pos = visible.iter().position(|&i| key(&self.inbox.messages[i]) == k);
            self.inbox.selected = pos
                .and_then(|p| visible.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| visible.get(q))))
                .map(|&i| key(&self.inbox.messages[i]));
        }
        // Remove it right away; the worker reports an error if the move fails.
        if let Some(i) = self.inbox.find(&k) {
            self.inbox.messages.remove(i);
            self.inbox.total = self.inbox.total.saturating_sub(1);
            self.messages_changed();
        }
        if let Some(cached) = self.account_caches.get_mut(&k.0) {
            let before = cached.messages.len();
            cached.messages.retain(|m| m.uid != k.1);
            cached.total = cached.total.saturating_sub(before - cached.messages.len());
            self.persist_account_cache(&k.0);
        }
        self.ensure_selected_body();
        let (account, uid) = k;
        self.send(Command::TrashMessages { account, uids: vec![uid] }, "Moving to Trash…");
    }

    /// Queue a command that locks the UI behind a progress window until it finishes.
    fn start_sweep(&mut self, cmd: Command, status: &'static str, title: &str, note: String) {
        let job_id = self.send(cmd, status);
        self.sweep = Some(Sweep {
            job_id,
            title: title.to_owned(),
            note,
            fraction: 0.0,
            text: "Starting…".into(),
        });
    }

    /// Move every ticked message to Trash, with one command per account.
    fn trash_checked(&mut self) {
        let checked: HashSet<MsgKey> = self.inbox.checked.drain().collect();
        if checked.is_empty() {
            return;
        }
        let before = self.inbox.messages.len();
        // Remove them right away, as with a single delete.
        self.inbox.messages.retain(|m| !checked.contains(&key(m)));
        self.inbox.total = self.inbox.total.saturating_sub(before - self.inbox.messages.len());
        self.messages_changed();
        let mut by_account: Vec<(String, Vec<u32>)> = Vec::new();
        for (account, uid) in checked {
            match by_account.iter_mut().find(|(a, _)| *a == account) {
                Some((_, uids)) => uids.push(uid),
                None => by_account.push((account, vec![uid])),
            }
        }
        for (account, mut uids) in by_account {
            uids.sort_unstable();
            if let Some(cached) = self.account_caches.get_mut(&account) {
                let uid_set: HashSet<u32> = uids.iter().copied().collect();
                let before = cached.messages.len();
                cached.messages.retain(|m| !uid_set.contains(&m.uid));
                cached.total = cached.total.saturating_sub(before - cached.messages.len());
                self.persist_account_cache(&account);
            }
            self.send(Command::TrashMessages { account, uids }, "Moving to Trash…");
        }
    }

    /// Rebuild cached blocked-sender matcher and bump dialog revision.
    fn blocked_senders_changed(&mut self) {
        self.blocked_matcher = BlockedMatcher::new(&self.config.blocked_senders);
        self.blocked.revision = self.blocked.revision.wrapping_add(1);
    }

    /// Optimistically remove messages matching a sender from the inbox and caches.
    fn remove_sender_locally(&mut self, account: Option<&str>, matcher: &BlockedMatcher) {
        let matches = |m: &Message| {
            account.is_none_or(|a| m.account == a)
                && m.from.as_ref().is_some_and(|f| matcher.is_blocked(&f.email))
        };
        let before = self.inbox.messages.len();
        self.inbox.messages.retain(|m| !matches(m));
        let removed = before - self.inbox.messages.len();
        if removed > 0 {
            self.inbox.total = self.inbox.total.saturating_sub(removed);
            self.messages_changed();
            self.ensure_selected_body();
        }
        let target_accounts: Vec<String> = match account {
            Some(a) => vec![a.to_owned()],
            None => self.account_caches.keys().cloned().collect(),
        };
        for acc in target_accounts {
            if let Some(cached) = self.account_caches.get_mut(&acc) {
                let before = cached.messages.len();
                cached.messages.retain(|m| !m.from.as_ref().is_some_and(|f| matcher.is_blocked(&f.email)));
                let diff = before - cached.messages.len();
                if diff > 0 {
                    cached.total = cached.total.saturating_sub(diff);
                    self.persist_account_cache(&acc);
                }
            }
        }
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.push_error(e);
        }
    }

    /// Remember which account to open at the next start.
    fn remember_account(&mut self, email: &str) {
        if self.config.last_account.as_deref() != Some(email) {
            self.config.last_account = Some(email.to_owned());
            self.save_config();
        }
    }

    /// Show another signed-in account's INBOX, or (`None`) every account's at once.
    fn switch_account(&mut self, choice: Option<String>) {
        let AuthState::SignedIn { active, .. } = &mut self.auth else { return };
        match choice {
            None if self.all_accounts => return,
            None => self.set_all_accounts(true),
            Some(email) => {
                if *active == email && !self.all_accounts {
                    return;
                }
                if *active != email {
                    *active = email.clone();
                    self.worker.send_untracked(Command::Activate(email.clone()));
                }
                self.remember_account(&email);
                self.set_all_accounts(false);
            }
        }
        // Instantly display cached mail, then run a lightweight incremental sync
        // without triggering a cross-account blocked sweep on every switch.
        self.load_view_from_cache();
        self.refresh_with_blocked(false);
    }

    fn set_all_accounts(&mut self, on: bool) {
        self.all_accounts = on;
        if self.config.show_all_accounts != on {
            self.config.show_all_accounts = on;
            self.save_config();
        }
    }

    /// Kick off a refresh when the auto-refresh interval has passed.
    fn auto_refresh(&mut self, ctx: &egui::Context) {
        let minutes = self.config.auto_refresh_minutes;
        if minutes == 0 || !matches!(self.auth, AuthState::SignedIn { .. }) || self.busy() {
            return;
        }
        let interval = Duration::from_secs(u64::from(minutes) * 60);
        match self.inbox.updated {
            Some((_, at)) if at.elapsed() < interval => ctx.request_repaint_after(interval - at.elapsed()),
            Some(_) => self.refresh(),
            None => {}
        }
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.worker.rx.try_recv() {
            match event {
                Event::SignedIn { accounts, active, store } => {
                    // A transient restore error (e.g. offline) arrives right after
                    // SignedIn, so clearing here doesn't hide it.
                    self.clear_errors();
                    self.signing_in = false;
                    self.device_code = None;
                    self.adding_account = false;
                    self.login_email.clear();
                    if self.login_client_id.trim().is_empty()
                        && let Some(a) = accounts.iter().find(|a| !a.client_id.is_empty())
                    {
                        self.login_client_id = a.client_id.clone();
                    }
                    let changed = self.active_email() != Some(active.as_str());
                    let accounts_changed = match &self.auth {
                        AuthState::SignedIn { accounts: old, .. } => *old != accounts,
                        _ => true,
                    };
                    // Populate disk cache for any newly loaded accounts (instant startup!).
                    for a in &accounts {
                        if !self.account_caches.contains_key(&a.email)
                            && let Some(cached) = cache::load_account(&a.email)
                        {
                            self.account_caches.insert(a.email.clone(), cached);
                        }
                    }
                    self.account_caches
                        .retain(|email, _| accounts.iter().any(|a| &a.email == email));

                    // The combined view only makes sense with two or more accounts.
                    let left_all = self.all_accounts && accounts.len() < 2;
                    if left_all {
                        self.set_all_accounts(false);
                    }
                    let refresh = if self.all_accounts { accounts_changed } else { changed || left_all };
                    self.auth = AuthState::SignedIn { accounts, active: active.clone(), store };
                    if changed {
                        self.remember_account(&active);
                    }
                    if refresh {
                        self.load_view_from_cache();
                        self.refresh();
                    }
                }
                Event::SignedOut => {
                    self.auth = AuthState::SignedOut;
                    self.signing_in = false;
                    self.adding_account = false;
                    self.inbox = Inbox::default();
                    self.account_caches.clear();
                    self.body_requested.clear();
                }
                Event::DeviceCode { user_code, verification_uri } => {
                    self.device_code = Some((user_code, verification_uri));
                }
                Event::SignInFailed { message, details } => {
                    self.signing_in = false;
                    self.device_code = None;
                    self.push_error_details(message, Some(details));
                }
                Event::SignInCancelled => {
                    self.signing_in = false;
                    self.device_code = None;
                }
                Event::Synced { account, sync } => {
                    self.apply_sync(&account, sync);
                }
                Event::SyncedAll { account, sync } => {
                    self.apply_sync_all(&account, sync);
                }
                Event::Older { account, messages, total } => {
                    if let Some(cached) = self.account_caches.get_mut(&account) {
                        cached.messages.extend(messages.iter().cloned());
                        cached.messages.sort_by_key(|m| std::cmp::Reverse(m.date));
                        cached.messages.dedup_by(|a, b| a.uid == b.uid);
                        cached.total = total;
                        self.persist_account_cache(&account);
                    }
                    let shown = !self.all_accounts && self.active_email() == Some(account.as_str());
                    if shown {
                        self.inbox.messages.extend(messages);
                        self.inbox.total = total;
                        self.messages_changed();
                        self.schedule_prefetch_for(&account, &self.inbox.messages);
                    }
                }
                Event::BodiesLoaded { account, bodies } => {
                    self.apply_bodies_loaded(&account, bodies);
                }
                Event::SearchResult { search, count, sample } => {
                    self.delete.result = Some(SearchResult { search, count, sample });
                }
                Event::Trashed { count, uids, what, resync } => {
                    // A single delete already left the list, so it needs no notice.
                    if count == 0 {
                        self.toast(format!("No emails{} found.", if what.is_empty() { String::new() } else { format!(" {what}") }));
                    } else if uids.len() != 1 {
                        let s = if count == 1 { "" } else { "s" };
                        let what = if what.is_empty() { String::new() } else { format!(" {what}") };
                        self.toast(format!("Moved {count} email{s}{what} to Trash."));
                    }
                    if resync {
                        self.refresh_when_idle = true;
                    }
                }
                Event::Progress { id, fraction, text } => {
                    if let Some(sweep) = &mut self.sweep
                        && sweep.job_id == id
                    {
                        sweep.fraction = fraction;
                        sweep.text = text;
                    }
                }
                Event::Done { id } => {
                    self.in_flight = self.in_flight.saturating_sub(1);
                    if let Some(sweep) = &self.sweep
                        && sweep.job_id == id
                    {
                        self.sweep = None;
                    }
                    if self.in_flight == 0 && std::mem::take(&mut self.refresh_when_idle) {
                        self.refresh_with_blocked(false);
                    }
                }
                Event::Error { message, details, signed_out } => {
                    if signed_out {
                        self.auth = AuthState::SignedOut;
                        self.inbox = Inbox::default();
                    }
                    self.push_error_details(message, details);
                }
            }
        }
    }

    fn toast(&mut self, message: String) {
        self.toasts.push(Toast::info(message));
    }

    fn push_error(&mut self, message: String) {
        self.push_error_details(message, None);
    }

    fn push_error_details(&mut self, message: String, details: Option<String>) {
        // Avoid stacking identical messages (e.g. repeated offline refreshes).
        if !self.toasts.iter().any(|t| t.error && t.message == message) {
            self.toasts.push(Toast::error(message, details));
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            theme::logo(ui, 26.0);
            ui.heading("Gatekeep");
            ui.add_space(6.0);
            match self.auth.clone() {
                AuthState::Checking => {
                    ui.spinner();
                    ui.weak("Checking stored session…");
                }
                AuthState::SignedOut => {
                    ui.weak("Signed out");
                }
                AuthState::SignedIn { accounts, active, store } => {
                    if accounts.len() > 1 {
                        // `None` is the combined view.
                        let current = if self.all_accounts { None } else { Some(active.clone()) };
                        let mut chosen = current.clone();
                        let all_label = format!("All accounts ({})", accounts.len());
                        egui::ComboBox::from_id_salt("account_switch")
                            .selected_text(current.as_deref().unwrap_or(&all_label))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut chosen, None, &all_label).on_hover_text(format!(
                                    "The newest {ALL_ACCOUNTS_PAGE} INBOX emails from each account, in one list"
                                ));
                                ui.separator();
                                for a in &accounts {
                                    let label = format!("{} ({})", a.email, a.provider.name());
                                    ui.selectable_value(&mut chosen, Some(a.email.clone()), label);
                                }
                            });
                        if chosen != current {
                            self.switch_account(chosen);
                        }
                    } else {
                        ui.weak(format!("· {active}"));
                    }
                    if store == CredentialStore::File {
                        ui.label("⚠")
                            .on_hover_text("No OS keychain was available; your sign-in credentials are stored in a file in your config directory.");
                    }
                    if ui.button("+ Add account").clicked() {
                        self.adding_account = true;
                    }
                    if ui
                        .add_enabled(!self.all_accounts, egui::Button::new("Sign out"))
                        .on_hover_text(format!("Remove {active} from Gatekeep"))
                        .on_disabled_hover_text("Choose one account to sign it out")
                        .clicked()
                    {
                        self.cache_writer.remove(active.clone());
                        self.worker.send_untracked(Command::SignOut(active.clone()));
                    }
                }
            }
            if self.signing_in && self.device_code.is_none() {
                ui.spinner();
                ui.weak("Signing in…");
            }
        });
    }

    /// Errors are toasts too, so a new sign-in or refresh clears the old ones.
    fn clear_errors(&mut self) {
        self.toasts.retain(|t| !t.error);
    }
}

/// A notice in the bottom-right corner. Info toasts disappear by themselves. Error
/// toasts stay until dismissed, so the user has time to read and copy their Details.
struct Toast {
    message: String,
    /// Full technical text for an error, hidden until expanded.
    details: Option<String>,
    expanded: bool,
    error: bool,
    shown: Instant,
}

impl Toast {
    fn info(message: String) -> Self {
        Self { message, details: None, expanded: false, error: false, shown: Instant::now() }
    }

    fn error(message: String, details: Option<String>) -> Self {
        Self { message, details, expanded: false, error: true, shown: Instant::now() }
    }
}

/// Width of a toast, so long error messages wrap instead of stretching the window.
const TOAST_WIDTH: f32 = 340.0;

impl GatekeepApp {
    /// Draw the toasts stacked in the bottom-right corner, dropping expired info toasts.
    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|t| t.error || t.shown.elapsed() < TOAST_LIFETIME);
        if self.toasts.iter().any(|t| !t.error) {
            // Repaint so info toasts expire on time without any user input.
            ctx.request_repaint_after(Duration::from_millis(200));
        }
        if self.toasts.is_empty() {
            return;
        }
        let mut dismiss = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -16.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let error_color = ui.visuals().error_fg_color;
                for (i, t) in self.toasts.iter_mut().enumerate() {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.set_max_width(TOAST_WIDTH);
                        ui.horizontal(|ui| {
                            if t.error {
                                ui.colored_label(error_color, "⚠");
                            }
                            ui.add(egui::Label::new(&t.message).wrap().selectable(t.error));
                        });
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.small_button("✕").on_hover_text("Dismiss").clicked() {
                                    dismiss = Some(i);
                                }
                                if let Some(details) = &t.details {
                                    let label = if t.expanded { "Hide details" } else { "Details" };
                                    if ui.small_button(label).clicked() {
                                        t.expanded = !t.expanded;
                                    }
                                    if t.expanded && ui.small_button("Copy").on_hover_text("Copy the full error").clicked() {
                                        ui.ctx().copy_text(format!("{}\n\n{details}", t.message));
                                    }
                                }
                            });
                        });
                        if let (true, Some(details)) = (t.expanded, &t.details) {
                            ui.add(egui::Label::new(egui::RichText::new(details).monospace()).wrap().selectable(true));
                        }
                    });
                    ui.add_space(6.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }
}

impl GatekeepApp {
    fn login_form(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(48.0);
            theme::card(ui).inner_margin(28.0).show(ui, |ui| {
                ui.set_width(360.0);
                ui.vertical_centered(|ui| {
                    theme::logo(ui, 52.0);
                    ui.add_space(14.0);
                    let title = if self.adding_account { "Add an account" } else { "Sign in" };
                    ui.heading(title);
                    ui.add_space(6.0);
                    ui.weak("Gatekeep never sends mail or marks it as read. It only deletes mail when you ask it to (or block a sender), and deleted mail goes to your Trash (Deleted Items in Outlook).");
                });
                ui.add_space(14.0);

                ui.add_enabled_ui(!self.signing_in, |ui| {
                    ui.horizontal(|ui| {
                        for p in Provider::ALL {
                            ui.selectable_value(&mut self.login_provider, p, p.label());
                        }
                    });
                });
                ui.add_space(10.0);

                match self.login_provider {
                    Provider::Gmail => self.gmail_login_fields(ui),
                    Provider::Outlook => self.microsoft_login_fields(ui),
                }
                if self.adding_account
                    && self.device_code.is_none()
                    && ui.add_enabled(!self.signing_in, egui::Button::new("Cancel")).clicked()
                {
                    self.adding_account = false;
                    self.login_email.clear();
                    self.login_password.clear();
                }
            });
        });
    }

    fn primary_button(ui: &egui::Ui, label: &str) -> egui::Button<'static> {
        egui::Button::new(egui::RichText::new(label).strong().color(egui::Color32::WHITE))
            .fill(ui.visuals().hyperlink_color)
            .min_size(egui::vec2(ui.available_width(), 34.0))
    }

    fn gmail_login_fields(&mut self, ui: &mut egui::Ui) {
        ui.label("Email");
        ui.add(
            egui::TextEdit::singleline(&mut self.login_email)
                .hint_text("you@gmail.com")
                .desired_width(f32::INFINITY),
        );
        if Provider::detect(&self.login_email) == Some(Provider::Outlook) {
            ui.horizontal_wrapped(|ui| {
                ui.weak("That's a Microsoft address.");
                if ui.link("Sign in with Outlook instead").clicked() {
                    self.login_provider = Provider::Outlook;
                }
            });
        }
        ui.add_space(8.0);
        ui.label("App Password");
        let pw = ui.add(
            egui::TextEdit::singleline(&mut self.login_password)
                .password(true)
                .hint_text("16 letters")
                .desired_width(f32::INFINITY),
        );
        let enter = pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

        ui.add_space(14.0);
        let ready = !self.signing_in
            && !self.login_email.trim().is_empty()
            && !self.login_password.trim().is_empty();
        let label = if self.signing_in { "Signing in…" } else { "Sign in" };
        let clicked = ui.add_enabled(ready, Self::primary_button(ui, label)).clicked();
        if (clicked || enter) && ready {
            self.submit_login();
        }

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(8.0);
        ui.weak("Use an App Password, not your normal Google password. It needs 2-Step Verification turned on.");
        ui.hyperlink_to("Create an App Password", auth::APP_PASSWORD_URL);
        ui.add_space(8.0);
    }

    /// Outlook sign-in: Microsoft's device code flow. The user signs in on
    /// Microsoft's page in their browser and types the code shown here.
    fn microsoft_login_fields(&mut self, ui: &mut egui::Ui) {
        if let Some((code, uri)) = self.device_code.clone() {
            ui.label("1. Open this page in your browser:");
            ui.hyperlink_to(format!("{uri} ↗"), &uri);
            ui.add_space(8.0);
            ui.label("2. Enter this code and sign in to your Microsoft account:");
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(egui::RichText::new(&code).monospace().size(26.0).strong()).selectable(true));
                if ui.button("Copy").clicked() {
                    ui.ctx().copy_text(code.clone());
                }
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak("Waiting for you to finish signing in…");
            });
            ui.add_space(8.0);
            if ui.button("Cancel sign-in").clicked() {
                self.worker.cancel_sign_in();
            }
            ui.add_space(8.0);
            return;
        }

        ui.label("For Outlook.com, Hotmail, Live, MSN and Microsoft 365 accounts.");
        ui.weak("Microsoft doesn't allow passwords for this, so you sign in on Microsoft's own page in your browser. Gatekeep never sees your password.");
        ui.add_space(12.0);
        ui.label("Microsoft app client ID");
        ui.add(
            egui::TextEdit::singleline(&mut self.login_client_id)
                .hint_text("00000000-0000-0000-0000-000000000000")
                .desired_width(f32::INFINITY),
        );
        let client_id = self.login_client_id.trim().to_owned();
        let valid = is_client_id(&client_id);
        if !client_id.is_empty() && !valid {
            ui.colored_label(ui.visuals().warn_fg_color, "A client ID looks like 00000000-0000-0000-0000-000000000000.");
        }
        egui::CollapsingHeader::new("How do I get a client ID?")
            .default_open(client_id.is_empty())
            .show(ui, |ui| {
                ui.weak("Microsoft only lets registered apps use IMAP. Register one (free, once):");
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    "A personal Microsoft account (Outlook, Hotmail, Live) can't register apps on its own: \
                     Entra reports \"Selected user account does not exist in tenant 'Microsoft Services'\". \
                     First create your own tenant (e.g. by signing up for a free Azure account), or register \
                     the app with a work or school account. The personal account can still sign in to \
                     Gatekeep afterwards.",
                );
                ui.hyperlink_to("1. Open Microsoft Entra → App registrations → New registration ↗", ENTRA_APP_REGISTRATIONS_URL);
                ui.weak("2. Supported account types: \"Accounts in any organizational directory and personal Microsoft accounts\". No redirect URI.");
                ui.weak("3. Authentication: set \"Allow public client flows\" to Yes.");
                ui.weak("4. API permissions: add IMAP.AccessAsUser.All, offline_access, openid, email, profile.");
                ui.weak("5. Copy the Application (client) ID from Overview and paste it above.");
            });
        ui.add_space(12.0);
        let label = if self.signing_in { "Contacting Microsoft…" } else { "Sign in with Microsoft" };
        let ready = !self.signing_in && valid;
        if ui.add_enabled(ready, Self::primary_button(ui, label)).clicked() {
            self.clear_errors();
            self.signing_in = true;
            self.worker.sign_in_microsoft(client_id);
        }
        ui.add_space(8.0);
    }

    fn submit_login(&mut self) {
        let password = std::mem::take(&mut self.login_password);
        match Account::gmail(&self.login_email, &password) {
            Ok(account) => {
                self.clear_errors();
                self.signing_in = true;
                self.worker.send_untracked(Command::SignIn(account));
            }
            Err(e) => self.push_error(e.to_string()),
        }
    }
}

impl GatekeepApp {
    fn inbox_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            let refresh = ui
                .button("⟳ Refresh")
                .on_hover_text("Fetch new mail and clean up blocked senders in every account (F5)");
            let f5 = ui.input(|i| i.key_pressed(egui::Key::F5));
            if refresh.clicked() || f5 {
                self.refresh();
            }
            let minutes = self.config.auto_refresh_minutes;
            let label = |m: u32| if m == 0 { "Auto-refresh: off".to_owned() } else { format!("Auto-refresh: {m} min") };
            let mut chosen = minutes;
            egui::ComboBox::from_id_salt("auto_refresh")
                .selected_text(label(minutes))
                .show_ui(ui, |ui| {
                    for m in AUTO_REFRESH_CHOICES {
                        ui.selectable_value(&mut chosen, m, label(m));
                    }
                });
            if chosen != minutes {
                self.config.auto_refresh_minutes = chosen;
                self.save_config();
            }
            ui.separator();
            let single = !self.all_accounts;
            if ui
                .add_enabled(single, egui::Button::new("🗑 Delete emails…"))
                .on_hover_text("Move every email matching a filter to Trash")
                .on_disabled_hover_text("Choose one account to search it")
                .clicked()
                && let Some(account) = self.active_email().map(str::to_owned)
            {
                self.open_delete(account, DeleteFilter::default());
            }
            let n = self.config.blocked_senders.len();
            if ui.button(format!("⛔ Blocked ({n})…")).clicked() {
                self.blocked.open = true;
            }
            let clean = ui
                .add_enabled(n > 0, egui::Button::new("🧹 Delete blocked mail"))
                .on_hover_text("Search every account and move all mail from blocked senders and domains to Trash")
                .on_disabled_hover_text("No blocked senders yet");
            if clean.clicked() {
                let blocked = self.config.blocked_senders.clone();
                self.start_sweep(
                    Command::TrashBlocked { blocked },
                    "Deleting blocked mail…",
                    "Deleting blocked mail",
                    "Mail from blocked senders and domains is moved to Trash in every account.".into(),
                );
            }
            if let AuthState::SignedIn { active, .. } = &self.auth {
                let account = active.clone();
                let wipe = ui
                    .add_enabled(
                        single,
                        egui::Button::new(egui::RichText::new("🗑 Delete all email…").color(ui.visuals().error_fg_color)),
                    )
                    .on_hover_text("Move every email in this account to Trash")
                    .on_disabled_hover_text("Choose one account to delete its email");
                if wipe.clicked() {
                    self.wipe = Some(WipeConfirm { account, typed: String::new() });
                }
            }
            ui.separator();
            let listed = self.inbox.visible().len();
            if ui
                .add_enabled(listed > 0, egui::Button::new(format!("✨ Report on {listed} listed")))
                .on_hover_text("Ask Ollama for a briefing on every email in the list")
                .on_disabled_hover_text("No emails listed")
                .clicked()
            {
                // Reopening shows the last report; "Write again" in the window makes a new one.
                if self.ai.report.is_none() {
                    self.start_report();
                }
                self.ai.report_open = true;
            }
            if ui.button("⚙ Ollama…").on_hover_text("Server and model used for summaries").clicked() {
                self.open_ai_settings();
            }
            let checked = self.inbox.checked.len();
            if checked > 0 {
                ui.separator();
                let delete = egui::Button::new(format!("🗑 Delete {checked} selected"));
                if ui.add(delete).on_hover_text("Move the checked emails to Trash").clicked() {
                    self.trash_checked();
                }
                if ui.small_button("Clear selection").clicked() {
                    self.inbox.checked.clear();
                }
            }
            ui.separator();
            if self.busy() {
                ui.spinner();
                ui.weak(self.status_label());
            } else if let Some((at, _)) = self.inbox.updated {
                ui.weak(format!("Updated {}", at.format("%H:%M")));
            }
        });
    }

    fn message_list(&mut self, ui: &mut egui::Ui, today: NaiveDate) {
        let visible_len = self.inbox.visible.len();
        egui::Panel::bottom("list_footer")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(10, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let loaded = self.inbox.messages.len();
                    if self.all_accounts {
                        let n = self.inbox.account_count();
                        let s = if n == 1 { "" } else { "s" };
                        ui.weak(format!("{loaded} from {n} account{s}"))
                            .on_hover_text(format!("The newest {ALL_ACCOUNTS_PAGE} INBOX emails from each account"));
                    } else {
                        ui.weak(format!("{loaded} of {} loaded", self.inbox.total));
                    }
                    if !self.all_accounts && loaded < self.inbox.total {
                        let label = format!("Load {} more", self.config.page_size);
                        if ui.button(label).clicked() {
                            self.load_older();
                        }
                    }
                    if visible_len > 0 && ui.small_button("Select all shown").clicked() {
                        for &i in &self.inbox.visible {
                            let k = key(&self.inbox.messages[i]);
                            self.inbox.checked.insert(k);
                        }
                    }
                });
            });
        if visible_len == 0 {
            ui.add_space(48.0);
            ui.vertical_centered(|ui| {
                if self.busy() && self.inbox.messages.is_empty() {
                    ui.spinner();
                    ui.label("Loading inbox…");
                } else {
                    ui.label(egui::RichText::new("📭").size(36.0));
                    ui.add_space(6.0);
                    ui.weak("Nothing in this view.");
                }
            });
            return;
        }
        // Up/Down move the selection within the current view.
        let step = ui.input(|i| {
            i.key_pressed(egui::Key::ArrowDown) as i32 - i.key_pressed(egui::Key::ArrowUp) as i32
        });
        let typing = ui.ctx().egui_wants_keyboard_input();
        if !typing
            && ui.input(|i| i.key_pressed(egui::Key::Delete))
            && let Some(k) = self.inbox.selected.clone()
        {
            self.trash_message(k);
            return;
        }
        let mut scroll_to = None;
        let mut selection_changed = false;
        if step != 0 && !typing {
            let pos = self.inbox.selected.as_ref().and_then(|sel| {
                self.inbox
                    .visible
                    .iter()
                    .position(|&i| {
                        let m = &self.inbox.messages[i];
                        m.uid == sel.1 && m.account == sel.0
                    })
            });
            let next = match pos {
                Some(p) => (p as i32 + step).clamp(0, visible_len as i32 - 1) as usize,
                None => 0,
            };
            self.inbox.selected = Some(key(&self.inbox.messages[self.inbox.visible[next]]));
            scroll_to = Some(next);
            selection_changed = true;
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if let Some(row) = scroll_to {
            // Keep the keyboard selection on screen.
            let row_top = row as f32 * ROW_HEIGHT;
            let view_h = ui.available_height();
            let id = ui.make_persistent_id("message_list_scroll");
            let offset = egui::scroll_area::State::load(ui.ctx(), id).map_or(0.0, |s| s.clamped_offset().y);
            if row_top < offset {
                area = area.vertical_scroll_offset(row_top);
            } else if row_top + ROW_HEIGHT > offset + view_h {
                area = area.vertical_scroll_offset(row_top + ROW_HEIGHT - view_h);
            }
        }
        let show_account = self.all_accounts;
        area.id_salt("message_list_scroll")
            .show_rows(ui, ROW_HEIGHT, visible_len, |ui, rows| {
                for row in rows {
                    let i = self.inbox.visible[row];
                    let msg = &self.inbox.messages[i];
                    let selected = self
                        .inbox
                        .selected
                        .as_ref()
                        .is_some_and(|sel| sel.1 == msg.uid && sel.0 == msg.account);
                    let was_checked =
                        !self.inbox.checked.is_empty() && self.inbox.checked.contains(&key(msg));
                    let mut checked = was_checked;
                    if message_row(ui, msg, &self.inbox.verdicts[i], selected, &mut checked, show_account, today)
                        .clicked()
                    {
                        self.inbox.selected = Some(key(msg));
                        selection_changed = true;
                    }
                    if checked && !was_checked {
                        self.inbox.checked.insert(key(msg));
                    } else if !checked && was_checked {
                        self.inbox.checked.remove(&key(msg));
                    }
                }
            });
        if selection_changed {
            self.ensure_selected_body();
        }
    }

    fn reading_pane(&self, ui: &mut egui::Ui) -> Option<PaneAction> {
        let Some(i) = self.inbox.selected.as_ref().and_then(|k| self.inbox.find(k)) else {
            ui.vertical_centered(|ui| {
                ui.add_space(ui.available_height() / 2.0 - 40.0);
                ui.label(egui::RichText::new("📬").size(44.0));
                ui.add_space(6.0);
                ui.weak("Select a message to read it.");
            });
            return None;
        };
        let msg = &self.inbox.messages[i];
        let account = msg.account.as_str();
        let provider = self.provider_of(account);
        let mut action = None;
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("🗑 Delete")
                .on_hover_text("Move this email to Trash (Delete key)")
                .clicked()
            {
                action = Some(PaneAction::Trash(key(msg)));
            }
            let summary = self.ai.summaries.get(&key(msg));
            let label = if summary.is_some() { "✨ Summarize again" } else { "✨ Summarize" };
            if ui
                .add_enabled(msg.body_loaded, egui::Button::new(label))
                .on_hover_text("Ask Ollama for a short summary of this email")
                .on_disabled_hover_text("Waiting for message body to load…")
                .clicked()
            {
                action = Some(PaneAction::Summarize(key(msg)));
            }
            if let Some(from) = &msg.from {
                if ui
                    .button("Delete all from sender")
                    .on_hover_text(format!("Move every email from {} in {account} to Trash", from.email))
                    .clicked()
                {
                    action = Some(PaneAction::DeleteFrom(account.to_owned(), from.email.clone()));
                }
                if ui
                    .button("Review sender deletion…")
                    .on_hover_text(format!("Open the Delete emails window filled in for {}", from.email))
                    .clicked()
                {
                    action = Some(PaneAction::ReviewFrom(account.to_owned(), from.email.clone()));
                }
                let blocked_by = self.blocked_matcher.blocked_by(&from.email);
                if ui
                    .add_enabled(blocked_by.is_none(), egui::Button::new("⛔ Block sender"))
                    .on_hover_text("Move all existing and future mail from this sender to Trash, in every account")
                    .on_disabled_hover_text(format!("Already blocked by \"{}\"", blocked_by.unwrap_or_default()))
                    .clicked()
                {
                    action = Some(PaneAction::Block(from.email.clone()));
                }
                if let Some(domain) = filter::domain_of(&from.email) {
                    // A blocked parent domain already covers this one.
                    let domain_blocked = self.blocked_matcher.domain_blocked_by(&domain);
                    if ui
                        .add_enabled(domain_blocked.is_none(), egui::Button::new("⛔ Block domain"))
                        .on_hover_text(format!(
                            "Move all existing and future mail from any address at {domain} to Trash, in every account"
                        ))
                        .on_disabled_hover_text(format!("Already blocked by \"{}\"", domain_blocked.unwrap_or_default()))
                        .clicked()
                    {
                        action = Some(PaneAction::Block(domain));
                    }
                }
            }
        });
        ui.add_space(8.0);

        // Header card: who it's from, when, and the subject.
        theme::card(ui).show(ui, |ui| {
            ui.horizontal(|ui| {
                let name = msg.from.as_ref().map_or("(unknown sender)", |a| a.short());
                let (avatar, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
                theme::paint_avatar(ui.painter(), avatar, name);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(egui::RichText::new(name).strong()).truncate());
                    if let Some(from) = msg.from.as_ref().filter(|a| !a.name.is_empty()) {
                        ui.add(egui::Label::new(egui::RichText::new(&from.email).weak()).truncate());
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    if let Some(date) = msg.date {
                        ui.weak(date.format("%a, %e %b %Y · %H:%M").to_string());
                    }
                });
            });
            ui.add_space(10.0);
            let subject = if msg.subject.is_empty() { "(no subject)" } else { &msg.subject };
            ui.add(egui::Label::new(egui::RichText::new(subject).heading().strong()).wrap());

            let recipients = [("To", join(&msg.to)), ("Cc", join(&msg.cc))];
            if self.all_accounts || recipients.iter().any(|(_, v)| !v.is_empty()) {
                ui.add_space(8.0);
                egui::Grid::new("headers").num_columns(2).spacing([10.0, 3.0]).show(ui, |ui| {
                    if self.all_accounts {
                        ui.weak("Account");
                        ui.label(format!("{account} ({})", provider.name()));
                        ui.end_row();
                    }
                    for (name, value) in recipients {
                        if !value.is_empty() {
                            ui.weak(name);
                            ui.add(egui::Label::new(value).wrap());
                            ui.end_row();
                        }
                    }
                });
            }

            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                // Outlook on the web has no link to a message by its Message-ID.
                if provider == Provider::Gmail
                    && let Some(url) = msg.web_url(Some(account))
                {
                    ui.hyperlink_to("Open in Gmail ↗", url);
                }
                let verdict = &self.inbox.verdicts[i];
                for &r in &verdict.matched {
                    if let Some(rule) = self.config.rules.get(r) {
                        let chip = egui::RichText::new(format!("rule: {}", rule.display_name())).small();
                        egui::Frame::new()
                            .fill(ui.visuals().hyperlink_color.gamma_multiply(0.2))
                            .corner_radius(10.0)
                            .inner_margin(egui::Margin::symmetric(8, 2))
                            .show(ui, |ui| ui.label(chip));
                    }
                }
            });
        });

        ui.add_space(10.0);
        egui::ScrollArea::vertical()
            .id_salt(("body", account, msg.uid))
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.set_max_width(760.0);
                if let Some(t) = self.ai.summaries.get(&key(msg)) {
                    theme::card(ui).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.strong("✨ Summary");
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if t.active() {
                                    if ui.small_button("Stop").clicked() {
                                        action = Some(PaneAction::StopAi(t.job));
                                    }
                                } else if !t.text.is_empty() && ui.small_button("Copy").clicked() {
                                    ui.ctx().copy_text(t.tidied.clone());
                                }
                            });
                        });
                        ui.add_space(4.0);
                        if ai_text_ui(ui, t) {
                            action = Some(PaneAction::AiSettings);
                        }
                    });
                    ui.add_space(10.0);
                }
                if !msg.body_loaded {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Loading message…");
                    });
                } else if msg.body.trim().is_empty() {
                    ui.weak(format!(
                        "No text body was downloaded. Messages over 1 MB (usually large attachments) are listed from their headers only; open it in {} to read it.",
                        provider.name()
                    ));
                } else {
                    ui.add(egui::Label::new(&msg.body).wrap().selectable(true));
                }
            });
        action
    }

    /// Open the "Delete emails" window for one account.
    fn open_delete(&mut self, account: String, filter: DeleteFilter) {
        if self.delete.account != account || filter != DeleteFilter::default() {
            self.delete = DeleteDialog { open: true, account, filter, result: None };
        } else {
            self.delete.open = true;
        }
    }

    fn delete_window(&mut self, ctx: &egui::Context) {
        let account = self.delete.account.clone();
        let provider = self.provider_of(&account);
        let mut open = self.delete.open;
        let mut send = None;
        egui::Window::new("Delete emails")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Find emails anywhere in {account} (not only the loaded ones) and move them to {}'s {}.",
                    provider.name(),
                    provider.trash_name()
                ));
                ui.add_space(6.0);
                let f = &mut self.delete.filter;
                egui::Grid::new("delete_filter").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("From");
                    ui.add(egui::TextEdit::singleline(&mut f.from).hint_text("address or domain").desired_width(280.0));
                    ui.end_row();
                    ui.label("Subject contains");
                    ui.add(egui::TextEdit::singleline(&mut f.subject).desired_width(280.0));
                    ui.end_row();
                    ui.label("Older than");
                    ui.horizontal(|ui| {
                        ui.add(egui::DragValue::new(&mut f.older_than_days).range(0..=36500).suffix(" days"));
                        ui.weak("(0 = any age)");
                    });
                    ui.end_row();
                    // Only Gmail understands its search syntax.
                    if provider == Provider::Gmail {
                        ui.label("Gmail search");
                        ui.add(
                            egui::TextEdit::singleline(&mut f.raw)
                                .hint_text("optional, e.g. has:attachment larger:5M")
                                .desired_width(280.0),
                        );
                        ui.end_row();
                    }
                    ui.label("");
                    ui.checkbox(&mut f.inbox_only, "Only emails in the Inbox");
                    ui.end_row();
                });
                ui.add_space(6.0);
                let search = self.delete.filter.search(provider);
                match &search {
                    Some(s) => ui.weak(format!("Search: {}", s.describe(provider))),
                    None if provider == Provider::Gmail => {
                        ui.weak("Fill in at least one of From, Subject, Older than, or Gmail search.")
                    }
                    None => ui.weak("Fill in at least one of From, Subject, or Older than."),
                };
                let find = ui.add_enabled(search.is_some(), egui::Button::new("🔍 Find matching emails"));
                if find.clicked() {
                    self.delete.result = None;
                    send = search
                        .clone()
                        .map(|search| (Command::Search { account: account.clone(), search }, "Searching…"));
                }
                if let Some(r) = &self.delete.result {
                    ui.separator();
                    if Some(&r.search) != search.as_ref() {
                        ui.weak("The filter changed. Search again before deleting.");
                    } else if r.count == 0 {
                        ui.label("No emails match.");
                    } else {
                        let s = if r.count == 1 { "" } else { "s" };
                        ui.strong(format!("{} email{s} match.", r.count));
                        if !r.sample.is_empty() {
                            let today = Local::now().date_naive();
                            ui.weak("Most recent:");
                            for m in &r.sample {
                                let date = m.date.map(|d| short_date(d, today)).unwrap_or_default();
                                let from = m.from.as_ref().map_or("?", |a| a.short());
                                let subject = if m.subject.is_empty() { "(no subject)" } else { &m.subject };
                                ui.add(egui::Label::new(format!("{date}  {from} — {subject}")).truncate());
                            }
                        }
                        ui.add_space(6.0);
                        let danger = egui::Button::new(
                            egui::RichText::new(format!("Move {} email{s} to {}", r.count, provider.trash_name()))
                                .color(egui::Color32::WHITE),
                        )
                        .fill(ui.visuals().error_fg_color);
                        if ui.add(danger).clicked() {
                            let cmd = Command::TrashMatching { account: account.clone(), search: r.search.clone() };
                            send = Some((cmd, "Moving to Trash…"));
                        }
                        ui.weak(match provider {
                            Provider::Gmail => "Gmail keeps Trash for 30 days, then deletes it permanently.",
                            Provider::Outlook => "You can restore them from Deleted Items in Outlook until it's emptied.",
                        });
                    }
                }
            });
        if let Some((cmd, status)) = send {
            if matches!(cmd, Command::TrashMatching { .. }) {
                self.delete.result = None;
                open = false;
            }
            self.send(cmd, status);
        }
        self.delete.open = open;
    }

    fn blocked_window(&mut self, ctx: &egui::Context) {
        let mut open = self.blocked.open;
        let mut remove = None;
        let mut add = None;
        egui::Window::new("Blocked senders")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label("Mail from these addresses and domains is moved to Trash on every refresh, in every signed-in account, including mail that's already there.");
                if self.config.auto_refresh_minutes == 0 {
                    ui.weak("Auto-refresh is off, so this only happens when you click Refresh.");
                }
                ui.weak("Gatekeep has to be running for this to work. To block on the server even when Gatekeep is closed, add a filter in Gmail's settings or a blocked sender in Outlook's settings.");
                ui.add_space(6.0);
                if self.config.blocked_senders.is_empty() {
                    ui.weak("No blocked senders. Add an address, or a domain to block everyone at it.");
                } else {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.blocked.search)
                            .hint_text("🔍 Search blocked senders")
                            .desired_width(f32::INFINITY),
                    );
                    ui.add_space(4.0);
                    let needle = self.blocked.search.trim().to_lowercase();
                    // Recompute filtered/sorted lists only when the search text or block list changes.
                    if self.blocked.cached_query != needle || self.blocked.cached_revision != self.blocked.revision {
                        let mut entries: Vec<(usize, String)> = self
                            .config
                            .blocked_senders
                            .iter()
                            .enumerate()
                            .filter(|(_, s)| needle.is_empty() || s.to_lowercase().contains(&needle))
                            .map(|(i, s)| (i, s.clone()))
                            .collect();
                        entries.sort_by_key(|(_, s)| s.to_lowercase());
                        let (emails, domains): (Vec<_>, Vec<_>) =
                            entries.into_iter().partition(|(_, s)| s.contains('@'));
                        self.blocked.cached_emails = emails;
                        self.blocked.cached_domains = domains;
                        self.blocked.cached_query = needle;
                        self.blocked.cached_revision = self.blocked.revision;
                    }
                    if self.blocked.cached_emails.is_empty() && self.blocked.cached_domains.is_empty() {
                        ui.weak("No blocked senders match your search.");
                    } else {
                        // Capped height so a long list scrolls inside the window.
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                for (title, list) in [
                                    ("Email addresses", &self.blocked.cached_emails),
                                    ("Domains", &self.blocked.cached_domains),
                                ] {
                                    if list.is_empty() {
                                        continue;
                                    }
                                    ui.strong(format!("{title} ({})", list.len()));
                                    for (i, sender) in list {
                                        ui.horizontal(|ui| {
                                            if ui.small_button("✕").on_hover_text("Unblock").clicked() {
                                                remove = Some(*i);
                                            }
                                            ui.label(sender);
                                        });
                                    }
                                    ui.add_space(6.0);
                                }
                            });
                    }
                }
                ui.separator();
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.blocked.input)
                            .hint_text("news@shop.com or shop.com")
                            .desired_width(240.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Block").clicked() || enter {
                        match filter::validate_sender(&self.blocked.input) {
                            Ok(s) => add = Some(s),
                            Err(e) => self.blocked.input_error = Some(e),
                        }
                    }
                });
                if let Some(e) = self.blocked.input_error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            });
        self.blocked.open = open;
        if let Some(i) = remove {
            self.config.blocked_senders.remove(i);
            self.blocked_senders_changed();
            self.save_config();
        }
        if let Some(s) = add {
            self.blocked.input.clear();
            self.blocked.input_error = None;
            self.blocked.confirm = Some(s);
        }
    }

    fn report_window(&mut self, ctx: &egui::Context) {
        if !self.ai.report_open {
            return;
        }
        let Some(report) = &self.ai.report else {
            self.ai.report_open = false;
            return;
        };
        let mut open = true;
        let (mut rewrite, mut stop, mut settings) = (false, false, false);
        let listed_count = self.inbox.visible.len();
        let list_changed = listed_count != report.keys.len()
            || self
                .inbox
                .visible
                .iter()
                .zip(report.keys.iter())
                .any(|(&i, k)| {
                    let m = &self.inbox.messages[i];
                    m.uid != k.1 || m.account != k.0
                });
        egui::Window::new("✨ Inbox report")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(560.0)
            .default_height(480.0)
            .show(ctx, |ui| {
                let listed = report.keys.len();
                let s = if listed == 1 { "" } else { "s" };
                if let Some(covered) = report.covered.filter(|&c| c < listed) {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!(
                            "Covers the newest {covered} of the {listed} emails listed; the rest didn't fit in the model's context. \
                             Narrow the list (or summarize some emails first) to include more."
                        ),
                    );
                } else {
                    ui.weak(format!("Covers the {listed} email{s} that were listed."));
                }
                ui.horizontal(|ui| {
                    if report.ai.active() {
                        stop = ui.button("Stop").clicked();
                    } else {
                        rewrite = ui
                            .button(format!("⟳ Write again ({listed_count} listed)"))
                            .on_hover_text("Write a new report on the emails listed now")
                            .clicked();
                        if !report.ai.text.is_empty() && ui.button("Copy").clicked() {
                            ui.ctx().copy_text(report.ai.tidied.clone());
                        }
                    }
                    if list_changed {
                        ui.weak("The list has changed since.");
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    settings = ai_text_ui(ui, &report.ai);
                });
            });
        let job = report.ai.job;
        self.ai.report_open = open;
        if stop {
            self.stop_ai(job);
        }
        if rewrite {
            self.start_report();
        }
        if settings {
            self.open_ai_settings();
        }
    }

    fn ai_settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.ai.settings_open;
        let (mut save, mut check) = (false, false);
        egui::Window::new("Ollama settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .show(ctx, |ui| {
                ui.label("Summaries and reports are written by Ollama, which runs AI models on your own computer.");
                ui.weak("Email text is sent only to the server below. Keep it on this computer (localhost) to keep your mail private.");
                ui.add_space(6.0);
                let o = &mut self.config.ollama;
                egui::Grid::new("ollama_settings").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("Server");
                    let url = ui.add(egui::TextEdit::singleline(&mut o.url).hint_text(ollama::DEFAULT_URL).desired_width(260.0));
                    if url.lost_focus() {
                        if o.url.trim().is_empty() {
                            o.url = ollama::DEFAULT_URL.into();
                        }
                        save = true;
                        check = true;
                    }
                    ui.end_row();

                    ui.label("Model");
                    ui.horizontal(|ui| {
                        let installed = match &self.ai.models {
                            Some(Ok(m)) => m.clone(),
                            _ => Vec::new(),
                        };
                        let first = "First installed";
                        let before = o.model.clone();
                        egui::ComboBox::from_id_salt("ollama_model")
                            .selected_text(if o.model.is_empty() { first } else { o.model.as_str() })
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut o.model, String::new(), first);
                                for m in &installed {
                                    ui.selectable_value(&mut o.model, m.clone(), m);
                                }
                            });
                        save |= o.model != before;
                        check |= ui.small_button("⟳").on_hover_text("Check the installed models again").clicked();
                    });
                    ui.end_row();
                });
                ui.add_space(6.0);
                if self.ai.checking_models {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.weak("Checking Ollama…");
                    });
                } else {
                    match &self.ai.models {
                        Some(Ok(m)) if m.is_empty() => {
                            ui.colored_label(
                                ui.visuals().warn_fg_color,
                                "Ollama is running but has no models. Install one in a terminal, e.g. `ollama pull llama3.2`.",
                            );
                        }
                        Some(Ok(m)) => {
                            if !o.model.is_empty() && !m.contains(&o.model) {
                                ui.colored_label(ui.visuals().warn_fg_color, format!("{} isn't installed.", o.model));
                            } else {
                                let s = if m.len() == 1 { "" } else { "s" };
                                ui.weak(format!("✔ Connected. {} model{s} installed.", m.len()));
                            }
                        }
                        Some(Err(e)) => {
                            ui.colored_label(ui.visuals().error_fg_color, e);
                            ui.hyperlink_to("Get Ollama ↗", "https://ollama.com/download");
                        }
                        None => {}
                    }
                }
            });
        self.ai.settings_open = open;
        if save {
            self.save_config();
        }
        if check {
            self.check_models();
        }
    }

    /// Locks the UI while blocked mail is being cleaned up, with a progress bar.
    fn sweep_window(&self, ctx: &egui::Context) {
        let Some(sweep) = &self.sweep else { return };
        egui::Modal::new(egui::Id::unique("sweep_progress")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(&sweep.title);
            ui.add_space(6.0);
            ui.add(egui::ProgressBar::new(sweep.fraction).show_percentage().animate(true));
            ui.add_space(4.0);
            ui.label(&sweep.text);
            ui.weak(&sweep.note);
        });
    }

    /// Ask before moving the whole account to Trash. The user must type the
    /// address, so this can't happen by a stray click or Enter key.
    fn wipe_confirm_window(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &mut self.wipe else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("wipe_confirm")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.heading("Delete all email?");
            ui.add_space(4.0);
            ui.label(format!(
                "Every email in {} will be moved to Trash. This covers the whole account, not only the INBOX.",
                confirm.account
            ));
            ui.add_space(2.0);
            ui.weak("Nothing is permanently deleted, and mail in Trash can be restored from there.");
            ui.add_space(8.0);
            ui.label("Type the address to confirm:");
            ui.add(
                egui::TextEdit::singleline(&mut confirm.typed)
                    .hint_text(confirm.account.as_str())
                    .desired_width(f32::INFINITY),
            );
            let matches = confirm.typed.trim().eq_ignore_ascii_case(confirm.account.trim());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let go = egui::Button::new(egui::RichText::new("Delete all email").color(egui::Color32::WHITE))
                    .fill(ui.visuals().error_fg_color);
                if ui.add_enabled(matches, go).clicked() {
                    decision = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                if let Some(confirm) = self.wipe.take() {
                    let note = format!("Every email in {} is being moved to Trash.", confirm.account);
                    let cmd = Command::TrashEverything { account: confirm.account };
                    self.start_sweep(cmd, "Deleting all email…", "Deleting all email", note);
                }
            }
            Some(false) => self.wipe = None,
            None => {}
        }
    }

    /// Ask before blocking, since it immediately trashes existing mail.
    fn block_confirm_window(&mut self, ctx: &egui::Context) {
        let Some(sender) = self.blocked.confirm.clone() else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("block_confirm")).show(ctx, |ui| {
            ui.set_max_width(380.0);
            ui.heading(format!("Block {sender}?"));
            ui.add_space(4.0);
            if sender.contains('@') {
                ui.label("All existing mail from this sender will be moved to Trash now in every signed-in account, and new mail on every refresh.");
            } else {
                ui.label(format!(
                    "All existing mail from any address at {sender} (or its subdomains) will be moved to Trash now in every signed-in account, and new mail on every refresh."
                ));
                if filter::is_public_mail_domain(&sender) {
                    ui.add_space(4.0);
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        format!("⚠ {sender} is a public mail provider. Blocking it trashes mail from everyone who uses it, not only this sender."),
                    );
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let block = egui::Button::new(egui::RichText::new("Block and delete").color(egui::Color32::WHITE))
                    .fill(ui.visuals().error_fg_color);
                if ui.add(block).clicked() {
                    decision = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    decision = Some(false);
                }
            });
        });
        match decision {
            Some(true) => {
                self.blocked.confirm = None;
                if !self.config.blocked_senders.iter().any(|b| b.eq_ignore_ascii_case(&sender)) {
                    self.config.blocked_senders.push(sender.clone());
                    self.blocked_senders_changed();
                    self.save_config();
                }
                // Optimistically remove matching mail right away, then trash just this
                // newly blocked sender across every account in parallel.
                let matcher = BlockedMatcher::new(std::slice::from_ref(&sender));
                self.remove_sender_locally(None, &matcher);
                self.send(Command::TrashBlockedSender { sender }, "Blocking sender…");
            }
            Some(false) => self.blocked.confirm = None,
            None => {}
        }
    }

    fn inbox_ui(&mut self, ui: &mut egui::Ui) {
        let today = Local::now().date_naive();
        egui::Panel::top("inbox_toolbar")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(12, 10)))
            .show(ui, |ui| self.inbox_toolbar(ui));
        let list_bg = ui.visuals().extreme_bg_color;
        egui::Panel::left("message_list")
            .resizable(true)
            .default_size(420.0)
            .size_range(260.0..=800.0)
            .frame(egui::Frame::new().fill(list_bg).inner_margin(egui::Margin::symmetric(6, 6)))
            .show(ui, |ui| self.message_list(ui, today));
        let action = egui::CentralPanel::default()
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(18, 12)))
            .show(ui, |ui| self.reading_pane(ui))
            .inner;
        match action {
            Some(PaneAction::Trash(k)) => self.trash_message(k),
            Some(PaneAction::DeleteFrom(account, email)) => {
                let matcher = BlockedMatcher::new(std::slice::from_ref(&email));
                self.remove_sender_locally(Some(&account), &matcher);
                let filter = DeleteFilter { from: email, ..Default::default() };
                if let Some(search) = filter.search(self.provider_of(&account)) {
                    self.send(Command::TrashMatching { account, search }, "Moving to Trash…");
                }
            }
            Some(PaneAction::ReviewFrom(account, email)) => {
                self.open_delete(account, DeleteFilter { from: email, ..Default::default() });
            }
            Some(PaneAction::Block(email)) => match filter::validate_sender(&email) {
                Ok(s) => self.blocked.confirm = Some(s),
                Err(e) => self.push_error(e.to_string()),
            },
            Some(PaneAction::Summarize(k)) => self.summarize(k),
            Some(PaneAction::StopAi(job)) => self.stop_ai(job),
            Some(PaneAction::AiSettings) => self.open_ai_settings(),
            None => {}
        }
        let ctx = ui.ctx().clone();
        self.report_window(&ctx);
        self.ai_settings_window(&ctx);
        self.delete_window(&ctx);
        self.blocked_window(&ctx);
        self.block_confirm_window(&ctx);
    }
}

/// One clickable card-like row: an avatar, then sender and date, then subject and
/// snippet, with a selection checkbox at the right edge.
fn message_row(
    ui: &mut egui::Ui,
    msg: &Message,
    verdict: &Verdict,
    selected: bool,
    checked: &mut bool,
    show_account: bool,
    today: NaiveDate,
) -> egui::Response {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), egui::Sense::click());
    let accent = ui.visuals().hyperlink_color;
    let card = rect.shrink2(egui::vec2(2.0, 3.0));
    let fill = if selected {
        Some(accent.gamma_multiply(0.22))
    } else if verdict.highlight {
        Some(ui.visuals().warn_fg_color.gamma_multiply(0.14))
    } else if response.hovered() {
        Some(ui.visuals().widgets.hovered.weak_bg_fill)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(card, theme::RADIUS, fill);
    }
    if selected {
        // Accent bar on the left edge marks the open message.
        let bar = egui::Rect::from_min_size(card.left_top(), egui::vec2(3.0, card.height()));
        ui.painter().rect_filled(bar, 2.0, accent);
    }
    // Dim low-priority mail when it appears alongside important mail in "All".
    let dim = verdict.is_low_priority();
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(card.shrink2(egui::vec2(10.0, 6.0))));
    if dim {
        child.multiply_opacity(0.6);
    }
    let strong = |t: &str| {
        let t = egui::RichText::new(t);
        if msg.unread { t.strong() } else { t }
    };
    let sender = msg.from.as_ref().map_or("(unknown sender)", |a| a.short());
    child.horizontal(|ui| {
        let (avatar, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
        theme::paint_avatar(ui.painter(), avatar, sender);
        if msg.unread {
            // Unread dot on the avatar's top-right edge.
            ui.painter().circle_filled(avatar.right_top() + egui::vec2(-3.0, 3.0), 4.5, accent);
        }
        ui.add_space(8.0);
        ui.vertical(|ui| {
            // Leave the right edge free for the checkbox.
            ui.set_max_width(ui.available_width() - CHECK_WIDTH);
            ui.horizontal(|ui| {
                let date = msg.date.map(|d| short_date(d, today)).unwrap_or_default();
                // Date (and in the combined view, the account) on the right; the sender gets the rest.
                let right_to_left = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 18.0), right_to_left, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(date).small().weak()).selectable(false));
                    if show_account {
                        let tag = egui::RichText::new(&msg.account).small().color(accent);
                        ui.add(egui::Label::new(tag).selectable(false)).on_hover_text("Account");
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(strong(sender)).truncate().selectable(false));
                    });
                });
            });
            let subject = if msg.subject.is_empty() { "(no subject)" } else { &msg.subject };
            let mut line = egui::text::LayoutJob::default();
            let font = egui::TextStyle::Body.resolve(ui.style());
            let text_color = if msg.unread { ui.visuals().strong_text_color() } else { ui.visuals().text_color() };
            line.append(subject, 0.0, egui::TextFormat::simple(font.clone(), text_color));
            if !msg.snippet.is_empty() {
                let weak = ui.visuals().weak_text_color();
                line.append(" — ", 0.0, egui::TextFormat::simple(font.clone(), weak));
                line.append(&msg.snippet, 0.0, egui::TextFormat::simple(font, weak));
            }
            ui.add(egui::Label::new(line).truncate().selectable(false));
        });
        ui.add(egui::Checkbox::without_text(checked)).on_hover_text("Select to delete in bulk");
    });
    response
}

/// Time for today's mail, month and day for this year, full date otherwise.
fn short_date(d: DateTime<Local>, today: NaiveDate) -> String {
    if d.date_naive() == today {
        d.format("%H:%M").to_string()
    } else if d.year() == today.year() {
        d.format("%b %e").to_string()
    } else {
        d.format("%Y-%m-%d").to_string()
    }
}

/// A summary or report as it streams in. True if "Ollama settings…" was clicked.
fn ai_text_ui(ui: &mut egui::Ui, t: &AiText) -> bool {
    if !t.tidied.is_empty() {
        ui.add(egui::Label::new(&t.tidied).wrap().selectable(true));
    }
    match &t.state {
        AiState::Waiting => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.weak("Waiting for Ollama… The first request can take a while as the model loads.");
            });
        }
        AiState::Writing => {
            ui.spinner();
        }
        AiState::Done => {
            ui.add_space(4.0);
            ui.weak(format!("Written by {} with Ollama. AI can get details wrong.", t.model))
                .on_hover_text("Check the email itself before acting on it");
        }
        AiState::Stopped => {
            ui.weak("Stopped.");
        }
        AiState::Failed(e) => {
            ui.colored_label(ui.visuals().error_fg_color, e);
            return ui.link("Ollama settings…").clicked();
        }
    }
    false
}

fn join(addrs: &[crate::model::Address]) -> String {
    addrs.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
}

impl eframe::App for GatekeepApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain_events();
        self.drain_ai_events();
        self.auto_refresh(ui.ctx());
        if self.sweep.is_some() {
            // The progress modal blocks the mouse; drop key presses too so
            // shortcuts (Delete, F5, arrows) can't act behind it.
            ui.ctx().input_mut(|i| i.events.retain(|e| !matches!(e, egui::Event::Key { .. } | egui::Event::Text(_))));
        }

        egui::Panel::top("top_bar")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(14, 8)))
            .show(ui, |ui| {
                self.top_bar(ui);
            });
        if matches!(self.auth, AuthState::SignedIn { .. }) && !self.adding_account {
            self.inbox_ui(ui);
        } else {
            egui::CentralPanel::default().show(ui, |ui| {
                if self.adding_account || self.auth == AuthState::SignedOut {
                    self.login_form(ui);
                }
            });
        }
        let ctx = ui.ctx().clone();
        self.toasts_ui(&ctx);
        self.sweep_window(&ctx);
        self.wipe_confirm_window(&ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_client_ids() {
        assert!(is_client_id("0a1B2c3d-0000-4fFf-8888-123456789abc"));
        assert!(!is_client_id(""));
        assert!(!is_client_id("0a1b2c3d-0000-4fff-8888-123456789ab"));
        assert!(!is_client_id("0a1b2c3d00004fff8888123456789abc"));
        assert!(!is_client_id("0a1b2c3d-0000-4fff-8888-123456789abz"));
    }
}
