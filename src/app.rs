use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local, NaiveDate};
use eframe::egui;

use crate::auth::{self, Account, CredentialStore, Provider};
use crate::cache::{self, AccountCache, CacheWriter};
use crate::config::{Config, ThemeChoice};
use crate::filter::{self, BlockedMatcher, DeleteFilter, Search};
use crate::icons::{self, Icon};
use crate::mail::InboxSync;
use crate::model::Message;
use crate::ollama::{self, AiCommand, AiEvent, AiHandle, JobId};
use crate::rules::{Action as RuleAction, CompiledRules, Field, MatchKind, Rule, Verdict};
use crate::theme::{self, ButtonVariant, Colors};
use crate::ui as rich_ui;
use crate::worker::{self, AccountInfo, BodyTarget, CmdId, Command, Event, WorkerHandle};

/// Auto-refresh choices offered in the toolbar, in minutes (0 = off).
const AUTO_REFRESH_CHOICES: [u32; 5] = [0, 1, 5, 15, 30];

/// How long a toast stays on screen before it disappears.
const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// Height of one row in the message list (3 crisp lines: sender+date, subject, snippet).
const ROW_HEIGHT: f32 = 82.0;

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
    rules_dialog: RulesDialog,
    /// Login form fields. The password is cleared as soon as it is submitted.
    login_email: String,
    login_password: String,
    show_password: bool,
    /// Microsoft app client ID for Outlook sign-in, typed in the form. Pre-filled
    /// from an already signed-in Outlook account; nothing is read from build
    /// settings or config files.
    login_client_id: String,
    /// Showing the combined INBOX of every account instead of the active one.
    all_accounts: bool,
    inbox: Inbox,
    /// Local quick search query and active tab filter for the message list.
    list_search: String,
    list_filter: ListFilter,
    focus_search: bool,
    shortcuts_open: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ListFilter {
    #[default]
    All,
    Unread,
    Highlighted,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum BlockedTab {
    #[default]
    All,
    Addresses,
    Domains,
}

#[derive(Default)]
struct RulesDialog {
    open: bool,
    adding: bool,
    editing: Option<usize>,
    draft: Rule,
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
    /// Indices currently displayed in the list after applying `list_filter` and `list_search`.
    filtered: Vec<usize>,
    /// Cached counts for filter pill badges.
    unread_count: usize,
    highlight_count: usize,
    hidden_count: usize,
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
    tab: BlockedTab,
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
    CreateRuleFrom(String),
    CopyEmail(String),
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
            rules_dialog: RulesDialog::default(),
            login_email: String::new(),
            login_password: String::new(),
            show_password: false,
            login_client_id: String::new(),
            all_accounts,
            inbox: Inbox::default(),
            list_search: String::new(),
            list_filter: ListFilter::All,
            focus_search: false,
            shortcuts_open: false,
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
            self.recompute_verdict_caches();
        }
    }

    /// Recompile rules after user edits and refresh verdicts + filtered list.
    fn rules_changed(&mut self) {
        self.compiled_rules = CompiledRules::compile(&self.config.rules);
        self.has_body_rules = self
            .config
            .rules
            .iter()
            .any(|r| r.enabled && r.field == Field::Body && !r.pattern.trim().is_empty());
        self.inbox.verdicts = self
            .inbox
            .messages
            .iter()
            .map(|m| self.compiled_rules.evaluate(m))
            .collect();
        self.recompute_verdict_caches();
        self.save_config();
    }

    fn cycle_theme(&mut self, ctx: &egui::Context) {
        self.config.theme = self.config.theme.next();
        ctx.set_theme(match self.config.theme {
            ThemeChoice::System => egui::ThemePreference::System,
            ThemeChoice::Light => egui::ThemePreference::Light,
            ThemeChoice::Dark => egui::ThemePreference::Dark,
        });
        self.save_config();
    }

    fn recompute_verdict_caches(&mut self) {
        let inbox = &mut self.inbox;
        inbox.visible.clear();
        inbox.unread_count = 0;
        inbox.highlight_count = 0;
        inbox.hidden_count = 0;
        for (i, (m, v)) in inbox.messages.iter().zip(inbox.verdicts.iter()).enumerate() {
            if v.hidden {
                inbox.hidden_count += 1;
            } else {
                inbox.visible.push(i);
                if m.unread {
                    inbox.unread_count += 1;
                }
                if v.highlight {
                    inbox.highlight_count += 1;
                }
            }
        }
        if self.list_filter == ListFilter::Hidden && inbox.hidden_count == 0 {
            self.list_filter = ListFilter::All;
        }
        if self.list_filter == ListFilter::Highlighted && inbox.highlight_count == 0 {
            self.list_filter = ListFilter::All;
        }
        self.rebuild_filtered();
    }

    /// Rebuild `inbox.filtered` from the current `list_filter` and `list_search`.
    fn rebuild_filtered(&mut self) {
        let needle = self.list_search.trim().to_lowercase();
        let inbox = &mut self.inbox;
        inbox.filtered.clear();
        for (i, (m, v)) in inbox.messages.iter().zip(inbox.verdicts.iter()).enumerate() {
            let tab_ok = match self.list_filter {
                ListFilter::All => !v.hidden,
                ListFilter::Unread => !v.hidden && m.unread,
                ListFilter::Highlighted => !v.hidden && v.highlight,
                ListFilter::Hidden => v.hidden,
            };
            if !tab_ok {
                continue;
            }
            if !needle.is_empty() {
                let matches_sender = m.from.as_ref().is_some_and(|a| {
                    a.name.to_lowercase().contains(&needle) || a.email.to_lowercase().contains(&needle)
                });
                let matches_subj = m.subject.to_lowercase().contains(&needle);
                let matches_snip = m.snippet.to_lowercase().contains(&needle);
                if !matches_sender && !matches_subj && !matches_snip {
                    continue;
                }
            }
            inbox.filtered.push(i);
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
        self.recompute_verdict_caches();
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
            let list = if !self.inbox.filtered.is_empty() {
                &self.inbox.filtered
            } else {
                &self.inbox.visible
            };
            let pos = list.iter().position(|&i| key(&self.inbox.messages[i]) == k);
            self.inbox.selected = pos
                .and_then(|p| list.get(p + 1).or_else(|| p.checked_sub(1).and_then(|q| list.get(q))))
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
        let c = Colors::of(ui);
        let avail_w = ui.available_width();
        let compact = avail_w < 1080.0;
        let narrow = avail_w < 780.0;
        let signed_in = matches!(self.auth, AuthState::SignedIn { .. }) && !self.adding_account;

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            theme::logo(ui, 26.0);
            if !narrow {
                ui.add_space(2.0);
                ui.label(theme::semibold("Gatekeep", 16.0, c.text_primary));
            }

            match self.auth.clone() {
                AuthState::Checking => {
                    ui.add_space(8.0);
                    ui.spinner();
                    ui.label(egui::RichText::new("Restoring session…").size(13.0).color(c.text_muted));
                }
                AuthState::SignedOut => {
                    ui.add_space(6.0);
                    theme::badge_pill(ui, "Signed out", c.bg_hover, c.text_muted);
                }
                AuthState::SignedIn { accounts, active, store } if signed_in => {
                    ui.add_space(4.0);
                    // Account switcher pill menu
                    let all_label = format!("All accounts ({})", accounts.len());
                    let active_label = if self.all_accounts {
                        all_label.as_str()
                    } else {
                        active.as_str()
                    };
                    let provider_dot_color = if self.all_accounts {
                        c.accent
                    } else if self.provider_of(&active) == Provider::Gmail {
                        egui::Color32::from_rgb(234, 88, 76)
                    } else {
                        egui::Color32::from_rgb(56, 152, 236)
                    };
                    let menu_id = ui.make_persistent_id("account_menu_btn");
                    let max_acc_w = if narrow { 150.0 } else { 230.0 };
                    let btn_resp = egui::Frame::new()
                        .fill(c.bg_sidebar)
                        .stroke(egui::Stroke::new(1.0, c.border_subtle))
                        .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                        .inner_margin(egui::Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            ui.set_max_width(max_acc_w);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let (dot, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                                ui.painter().circle_filled(dot.center(), 3.8, provider_dot_color);
                                ui.add(
                                    egui::Label::new(theme::semibold(active_label, 13.0, c.text_primary))
                                        .truncate()
                                        .selectable(false),
                                );
                                let (chev, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                                icons::paint(ui.painter(), chev, Icon::ChevronDown, c.text_muted);
                            });
                        })
                        .response
                        .interact(egui::Sense::click());

                    egui::Popup::menu(&btn_resp)
                        .id(menu_id)
                        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                        .show(|ui| {
                            ui.set_min_width(240.0);
                            if accounts.len() > 1 {
                                let selected = self.all_accounts;
                                if ui
                                    .selectable_label(selected, &all_label)
                                    .on_hover_text(format!(
                                        "Newest {ALL_ACCOUNTS_PAGE} INBOX emails from each account"
                                    ))
                                    .clicked()
                                {
                                    self.switch_account(None);
                                }
                                ui.separator();
                            }
                            for a in &accounts {
                                let selected = !self.all_accounts && a.email == active;
                                let label = format!("{}  ·  {}", a.email, a.provider.name());
                                if ui.selectable_label(selected, label).clicked() {
                                    self.switch_account(Some(a.email.clone()));
                                }
                            }
                            ui.separator();
                            if theme::button(ui, Some(Icon::Plus), "Add account", ButtonVariant::Ghost).clicked() {
                                self.adding_account = true;
                            }
                            if ui
                                .add_enabled_ui(!self.all_accounts, |ui| {
                                    theme::button(ui, Some(Icon::LogOut), "Sign out this account", ButtonVariant::Ghost)
                                })
                                .inner
                                .on_hover_text(format!("Remove {active} from Gatekeep"))
                                .on_disabled_hover_text("Choose a single account to sign out")
                                .clicked()
                            {
                                self.cache_writer.remove(active.clone());
                                self.worker.send_untracked(Command::SignOut(active.clone()));
                            }
                            ui.separator();
                            if ui
                                .add_enabled_ui(!self.all_accounts, |ui| {
                                    theme::button(
                                        ui,
                                        Some(Icon::Trash),
                                        "Delete all email…",
                                        ButtonVariant::DangerGhost,
                                    )
                                })
                                .inner
                                .on_hover_text("Move every email in this account to Trash")
                                .on_disabled_hover_text("Choose a single account to wipe its mail")
                                .clicked()
                            {
                                self.wipe = Some(WipeConfirm { account: active.clone(), typed: String::new() });
                            }
                        });

                    if store == CredentialStore::File {
                        let (r, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::hover());
                        icons::paint(ui.painter(), r.shrink(3.0), Icon::AlertTriangle, c.warning);
                        resp.on_hover_text(
                            "No OS keychain was available; credentials are stored in a 0600 file in your config directory.",
                        );
                    }

                    if !narrow {
                        ui.add_space(2.0);
                        theme::vdivider(ui, 20.0);
                        ui.add_space(2.0);
                    }

                    // Refresh button + F5 / r shortcut
                    let typing = ui.ctx().egui_wants_keyboard_input();
                    let refresh_key = ui.input(|i| {
                        i.key_pressed(egui::Key::F5)
                            || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::R))
                    });
                    let refresh_label = if compact { "" } else { "Refresh" };
                    if theme::button(ui, Some(Icon::Refresh), refresh_label, ButtonVariant::Ghost)
                        .on_hover_text("Fetch new mail and sweep blocked senders (F5 or R)")
                        .clicked()
                        || refresh_key
                    {
                        self.refresh();
                    }

                    // Auto-refresh interval picker / live status
                    if self.busy() {
                        ui.spinner();
                        if !narrow {
                            ui.label(egui::RichText::new(self.status_label()).size(12.5).color(c.text_muted));
                        }
                    } else if !narrow {
                        let minutes = self.config.auto_refresh_minutes;
                        let short_auto = if minutes == 0 {
                            "Off".to_owned()
                        } else {
                            format!("{minutes}m")
                        };
                        let updated_tip = self
                            .inbox
                            .updated
                            .map(|(at, _)| format!("Auto-refresh interval · Last updated {}", at.format("%H:%M")))
                            .unwrap_or_else(|| "Auto-refresh interval".to_owned());
                        let auto_btn = theme::button(ui, Some(Icon::Clock), &short_auto, ButtonVariant::Ghost)
                            .on_hover_text(updated_tip);
                        egui::Popup::menu(&auto_btn)
                            .id(ui.make_persistent_id("auto_refresh_menu"))
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                            .show(|ui| {
                                ui.set_min_width(150.0);
                                ui.label(theme::semibold("Auto-refresh", 12.0, c.text_muted));
                                ui.add_space(2.0);
                                for m in AUTO_REFRESH_CHOICES {
                                    let lbl = if m == 0 {
                                        "Off".to_owned()
                                    } else {
                                        format!("Every {m} min")
                                    };
                                    if ui.selectable_label(minutes == m, lbl).clicked() && m != minutes {
                                        self.config.auto_refresh_minutes = m;
                                        self.save_config();
                                    }
                                }
                            });
                    }
                }
                AuthState::SignedIn { .. } => {}
            }

            if self.signing_in && self.device_code.is_none() {
                ui.add_space(6.0);
                ui.spinner();
                ui.label(egui::RichText::new("Signing in…").size(13.0).color(c.text_muted));
            }

            // Right utility cluster
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = if narrow { 3.0 } else { 5.0 };

                // Theme switcher (uses ThemeChoice::next + label!)
                let theme_icon = match self.config.theme {
                    ThemeChoice::System => Icon::Monitor,
                    ThemeChoice::Light => Icon::Sun,
                    ThemeChoice::Dark => Icon::Moon,
                };
                if theme::icon_button(ui, theme_icon, self.config.theme.label(), ButtonVariant::Ghost).clicked() {
                    let ctx = ui.ctx().clone();
                    self.cycle_theme(&ctx);
                }

                if signed_in {
                    if !narrow {
                        if theme::icon_button(
                            ui,
                            Icon::Keyboard,
                            "Keyboard shortcuts (?)",
                            if self.shortcuts_open {
                                ButtonVariant::Secondary
                            } else {
                                ButtonVariant::Ghost
                            },
                        )
                        .clicked()
                        {
                            self.shortcuts_open = !self.shortcuts_open;
                        }

                        if theme::icon_button(
                            ui,
                            Icon::Settings,
                            "Ollama AI settings…",
                            if self.ai.settings_open {
                                ButtonVariant::Secondary
                            } else {
                                ButtonVariant::Ghost
                            },
                        )
                        .clicked()
                        {
                            self.open_ai_settings();
                        }

                        theme::vdivider(ui, 20.0);
                    }

                    // Inbox AI Report
                    let listed = self.inbox.visible().len();
                    let listed_str = listed.to_string();
                    let report_lbl = if compact { "" } else { "Report" };
                    let report_resp = ui
                        .add_enabled_ui(listed > 0, |ui| {
                            theme::button_with_badge(
                                ui,
                                Some(Icon::Sparkles),
                                report_lbl,
                                (listed > 0).then_some(listed_str.as_str()),
                                ButtonVariant::Ai,
                            )
                        })
                        .inner
                        .on_hover_text("Ask Ollama for an AI briefing on every listed email")
                        .on_disabled_hover_text("No emails listed");
                    if report_resp.clicked() {
                        if self.ai.report.is_none() {
                            self.start_report();
                        }
                        self.ai.report_open = true;
                    }

                    // Bulk Delete filter dialog
                    let single = !self.all_accounts;
                    let bulk_lbl = if compact { "" } else { "Bulk delete" };
                    if ui
                        .add_enabled_ui(single, |ui| {
                            theme::button(ui, Some(Icon::Filter), bulk_lbl, ButtonVariant::Ghost)
                        })
                        .inner
                        .on_hover_text("Find and move matching emails to Trash")
                        .on_disabled_hover_text("Choose a single account to run a server search")
                        .clicked()
                        && let Some(account) = self.active_email().map(str::to_owned)
                    {
                        self.open_delete(account, DeleteFilter::default());
                    }

                    // Blocked senders
                    let blocked_n = self.config.blocked_senders.len();
                    let blocked_str = blocked_n.to_string();
                    let blocked_lbl = if compact { "" } else { "Blocked" };
                    if theme::button_with_badge(
                        ui,
                        Some(Icon::Ban),
                        blocked_lbl,
                        (blocked_n > 0 && !narrow).then_some(blocked_str.as_str()),
                        if self.blocked.open {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .on_hover_text("Manage blocked senders and domains")
                    .clicked()
                    {
                        self.blocked.open = !self.blocked.open;
                    }

                    // Filter rules
                    let active_rules = self.config.rules.iter().filter(|r| r.enabled).count();
                    let rules_str = active_rules.to_string();
                    let rules_lbl = if compact { "" } else { "Rules" };
                    if theme::button_with_badge(
                        ui,
                        Some(Icon::Sliders),
                        rules_lbl,
                        (active_rules > 0 && !narrow).then_some(rules_str.as_str()),
                        if self.rules_dialog.open {
                            ButtonVariant::Secondary
                        } else {
                            ButtonVariant::Ghost
                        },
                    )
                    .on_hover_text("Manage local inbox filter rules")
                    .clicked()
                    {
                        self.rules_dialog.open = !self.rules_dialog.open;
                    }
                }
            });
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
    /// Draw elevated toast cards in the bottom-right corner with status accent strips
    /// and a subtle expiry progress bar on info toasts.
    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|t| t.error || t.shown.elapsed() < TOAST_LIFETIME);
        if self.toasts.iter().any(|t| !t.error) {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        if self.toasts.is_empty() {
            return;
        }
        let mut dismiss = None;
        egui::Area::new(egui::Id::unique("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-18.0, -18.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                for (i, t) in self.toasts.iter_mut().enumerate() {
                    let accent = if t.error { c.danger } else { c.success };
                    let resp = egui::Frame::new()
                        .fill(c.bg_elevated)
                        .stroke(egui::Stroke::new(1.0, if t.error { c.danger_border } else { c.border_strong }))
                        .corner_radius(egui::CornerRadius::same(10))
                        .shadow(ui.visuals().popup_shadow)
                        .inner_margin(egui::Margin { left: 14, right: 12, top: 10, bottom: 10 })
                        .show(ui, |ui| {
                            ui.set_min_width(280.0);
                            ui.set_max_width(TOAST_WIDTH);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (ic_rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 18.0), egui::Sense::hover());
                                icons::paint(
                                    ui.painter(),
                                    egui::Rect::from_center_size(ic_rect.center(), egui::vec2(15.0, 15.0)),
                                    if t.error { Icon::AlertTriangle } else { Icon::Check },
                                    accent,
                                );
                                ui.vertical(|ui| {
                                    ui.set_max_width(TOAST_WIDTH - 68.0);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(&t.message).size(13.0).color(c.text_primary),
                                        )
                                        .wrap()
                                        .selectable(t.error),
                                    );
                                    if let Some(details) = &t.details {
                                        ui.add_space(4.0);
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 6.0;
                                            let label = if t.expanded { "Hide details" } else { "Details" };
                                            if theme::button(ui, None, label, ButtonVariant::Ghost).clicked() {
                                                t.expanded = !t.expanded;
                                            }
                                            if t.expanded
                                                && theme::button(ui, Some(Icon::Copy), "Copy", ButtonVariant::Ghost)
                                                    .on_hover_text("Copy the full error")
                                                    .clicked()
                                            {
                                                ui.ctx().copy_text(format!("{}\n\n{details}", t.message));
                                            }
                                        });
                                        if t.expanded {
                                            ui.add_space(4.0);
                                            theme::subtle_card(ui).inner_margin(8.0).show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(details)
                                                            .monospace()
                                                            .size(11.5)
                                                            .color(c.text_secondary),
                                                    )
                                                    .wrap()
                                                    .selectable(true),
                                                );
                                            });
                                        }
                                    }
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                    if theme::icon_button_sized(
                                        ui,
                                        Icon::Close,
                                        22.0,
                                        11.0,
                                        "Dismiss",
                                        ButtonVariant::Ghost,
                                    )
                                    .clicked()
                                    {
                                        dismiss = Some(i);
                                    }
                                });
                            });
                        });

                    let r = resp.response.rect;
                    let strip = egui::Rect::from_min_size(
                        r.left_top() + egui::vec2(0.0, 6.0),
                        egui::vec2(3.0, (r.height() - 12.0).max(6.0)),
                    );
                    ui.painter().rect_filled(strip, egui::CornerRadius::same(2), accent);

                    if !t.error {
                        let frac = 1.0 - (t.shown.elapsed().as_secs_f32() / TOAST_LIFETIME.as_secs_f32()).clamp(0.0, 1.0);
                        let bar_w = (r.width() - 16.0) * frac;
                        if bar_w > 1.0 {
                            let bar = egui::Rect::from_min_size(
                                egui::pos2(r.left() + 8.0, r.bottom() - 2.5),
                                egui::vec2(bar_w, 2.0),
                            );
                            ui.painter().rect_filled(bar, egui::CornerRadius::same(1), c.success.gamma_multiply(0.65));
                        }
                    }
                    ui.add_space(8.0);
                }
            });
        if let Some(i) = dismiss {
            self.toasts.remove(i);
        }
    }
}

impl GatekeepApp {
    fn login_form(&mut self, ui: &mut egui::Ui) {
        let c = Colors::of(ui);
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(36.0);
                theme::card(ui).inner_margin(28.0).show(ui, |ui| {
                    ui.set_width(410.0);
                    ui.vertical_centered(|ui| {
                        theme::logo(ui, 54.0);
                        ui.add_space(14.0);
                        let title = if self.adding_account {
                            "Add an email account"
                        } else {
                            "Welcome to Gatekeep"
                        };
                        ui.label(theme::semibold(title, 22.0, c.text_primary));
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new("Calm, debloated desktop mail with local filtering and bulk triage.")
                                .size(13.5)
                                .color(c.text_muted),
                        );
                        ui.add_space(12.0);
                        // Privacy guarantee badges
                        ui.horizontal(|ui| {
                            let pad = ((ui.available_width() - 320.0) * 0.5).max(0.0);
                            ui.add_space(pad);
                            theme::badge_pill(ui, "Read-only IMAP", c.success_soft, c.success);
                            theme::badge_pill(ui, "Never marks read", c.accent_soft, c.accent);
                            theme::badge_pill(ui, "Local AI", c.ai_soft, c.ai);
                        });
                    });

                    ui.add_space(20.0);

                    // Segmented provider switcher
                    ui.add_enabled_ui(!self.signing_in, |ui| {
                        egui::Frame::new()
                            .fill(c.bg_sidebar)
                            .stroke(egui::Stroke::new(1.0, c.border_subtle))
                            .corner_radius(egui::CornerRadius::same(10))
                            .inner_margin(3.0)
                            .show(ui, |ui| {
                                let half = (ui.available_width() - 4.0) * 0.5;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    for p in Provider::ALL {
                                        let active = self.login_provider == p;
                                        let (rect, resp) =
                                            ui.allocate_exact_size(egui::vec2(half, 32.0), egui::Sense::click());
                                        if active {
                                            ui.painter().rect_filled(rect, egui::CornerRadius::same(7), c.bg_surface);
                                            ui.painter().rect_stroke(
                                                rect,
                                                egui::CornerRadius::same(7),
                                                egui::Stroke::new(1.0, c.border_strong),
                                                egui::StrokeKind::Inside,
                                            );
                                        } else if resp.hovered() {
                                            ui.painter().rect_filled(rect, egui::CornerRadius::same(7), c.bg_hover);
                                        }
                                        let col = if active { c.text_primary } else { c.text_muted };
                                        let font = if active {
                                            theme::font_semibold(13.0)
                                        } else {
                                            theme::font_regular(13.0)
                                        };
                                        ui.painter().text(
                                            rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            p.label(),
                                            font,
                                            col,
                                        );
                                        if resp.clicked() {
                                            self.login_provider = p;
                                        }
                                    }
                                });
                            });
                    });

                    ui.add_space(16.0);

                    match self.login_provider {
                        Provider::Gmail => self.gmail_login_fields(ui),
                        Provider::Outlook => self.microsoft_login_fields(ui),
                    }

                    if self.adding_account && self.device_code.is_none() {
                        ui.add_space(6.0);
                        if ui
                            .add_enabled_ui(!self.signing_in, |ui| {
                                theme::button(ui, None, "Cancel", ButtonVariant::Ghost)
                            })
                            .inner
                            .clicked()
                        {
                            self.adding_account = false;
                            self.login_email.clear();
                            self.login_password.clear();
                            self.show_password = false;
                        }
                    }
                });
                ui.add_space(24.0);
            });
        });
    }

    fn gmail_login_fields(&mut self, ui: &mut egui::Ui) {
        let c = Colors::of(ui);
        ui.label(theme::semibold("Gmail address", 12.5, c.text_secondary));
        ui.add_space(3.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.login_email)
                .hint_text("you@gmail.com")
                .margin(egui::Margin::symmetric(10, 8))
                .desired_width(f32::INFINITY),
        );
        if Provider::detect(&self.login_email) == Some(Provider::Outlook) {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new("That looks like a Microsoft address.").size(12.0).color(c.warning));
                if ui.link("Switch to Outlook").clicked() {
                    self.login_provider = Provider::Outlook;
                }
            });
        }
        ui.add_space(12.0);
        ui.label(theme::semibold("App Password", 12.5, c.text_secondary));
        ui.add_space(3.0);
        let mut enter = false;
        ui.horizontal(|ui| {
            let pw = ui.add(
                egui::TextEdit::singleline(&mut self.login_password)
                    .password(!self.show_password)
                    .hint_text("16-letter App Password")
                    .margin(egui::Margin::symmetric(10, 8))
                    .desired_width((ui.available_width() - 38.0).max(120.0)),
            );
            enter = pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let eye_icon = if self.show_password { Icon::EyeOff } else { Icon::Eye };
            let tip = if self.show_password { "Hide password" } else { "Show password" };
            if theme::icon_button(ui, eye_icon, tip, ButtonVariant::Secondary).clicked() {
                self.show_password = !self.show_password;
            }
        });

        ui.add_space(16.0);
        let ready = !self.signing_in
            && !self.login_email.trim().is_empty()
            && !self.login_password.trim().is_empty();
        let label = if self.signing_in { "Signing in…" } else { "Sign in to Gmail" };
        let clicked = ui
            .add_enabled_ui(ready, |ui| theme::primary_cta(ui, label))
            .inner
            .clicked();
        if (clicked || enter) && ready {
            self.submit_login();
        }

        ui.add_space(16.0);
        theme::subtle_card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                egui::RichText::new("Use a Google App Password (requires 2-Step Verification), not your regular Google password.")
                    .size(12.0)
                    .color(c.text_muted),
            );
            ui.add_space(4.0);
            ui.hyperlink_to(
                egui::RichText::new("Create an App Password ↗").size(12.5).color(c.accent),
                auth::APP_PASSWORD_URL,
            );
        });
    }

    /// Outlook sign-in: Microsoft's device code flow. The user signs in on
    /// Microsoft's page in their browser and types the code shown here.
    fn microsoft_login_fields(&mut self, ui: &mut egui::Ui) {
        let c = Colors::of(ui);
        if let Some((code, uri)) = self.device_code.clone() {
            theme::subtle_card(ui).inner_margin(16.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::semibold("1. Open Microsoft sign-in in your browser", 13.0, c.text_primary));
                ui.add_space(4.0);
                ui.hyperlink_to(egui::RichText::new(format!("{uri} ↗")).size(13.0).color(c.accent), &uri);
                ui.add_space(12.0);
                ui.label(theme::semibold("2. Enter this verification code", 13.0, c.text_primary));
                ui.add_space(6.0);
                egui::Frame::new()
                    .fill(c.bg_input)
                    .stroke(egui::Stroke::new(1.0, c.accent_border))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(&code).monospace().size(24.0).color(c.text_primary).strong(),
                                )
                                .selectable(true),
                            );
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if theme::button(ui, Some(Icon::Copy), "Copy", ButtonVariant::Secondary).clicked() {
                                    ui.ctx().copy_text(code.clone());
                                    self.toast("Copied Microsoft sign-in code".into());
                                }
                            });
                        });
                    });
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        egui::RichText::new("Waiting for browser confirmation…")
                            .size(12.5)
                            .color(c.text_muted),
                    );
                });
            });
            ui.add_space(10.0);
            if theme::button(ui, None, "Cancel sign-in", ButtonVariant::Secondary).clicked() {
                self.worker.cancel_sign_in();
            }
            return;
        }

        ui.label(
            egui::RichText::new("Sign in with Microsoft OAuth for Outlook.com, Hotmail, Live, MSN, and Microsoft 365. Gatekeep never sees your password.")
                .size(12.5)
                .color(c.text_muted),
        );
        ui.add_space(12.0);
        ui.label(theme::semibold("Microsoft app client ID", 12.5, c.text_secondary));
        ui.add_space(3.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.login_client_id)
                .hint_text("00000000-0000-0000-0000-000000000000")
                .margin(egui::Margin::symmetric(10, 8))
                .desired_width(f32::INFINITY),
        );
        let client_id = self.login_client_id.trim().to_owned();
        let valid = is_client_id(&client_id);
        if !client_id.is_empty() && !valid {
            ui.add_space(4.0);
            ui.colored_label(c.warning, "Expected GUID format: 00000000-0000-0000-0000-000000000000.");
        }
        ui.add_space(8.0);
        egui::CollapsingHeader::new(theme::semibold("How to get a client ID (one-time setup)", 12.5, c.text_secondary))
            .default_open(client_id.is_empty())
            .show(ui, |ui| {
                theme::subtle_card(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.colored_label(
                        c.warning,
                        "Personal Microsoft accounts need their own Entra/Azure tenant (or a work/school account) to register an app, after which any personal account can sign in with the resulting ID.",
                    );
                    ui.add_space(6.0);
                    ui.hyperlink_to(
                        egui::RichText::new("1. Open Microsoft Entra → New registration ↗").size(12.0).color(c.accent),
                        ENTRA_APP_REGISTRATIONS_URL,
                    );
                    for step in [
                        "2. Supported account types: Organizational + personal Microsoft accounts. Leave Redirect URI empty.",
                        "3. Authentication: set \"Allow public client flows\" to Yes.",
                        "4. API permissions: add IMAP.AccessAsUser.All, offline_access, openid, email, profile.",
                        "5. Copy the Application (client) ID from Overview and paste it above.",
                    ] {
                        ui.label(egui::RichText::new(step).size(12.0).color(c.text_muted));
                    }
                });
            });
        ui.add_space(14.0);
        let label = if self.signing_in { "Contacting Microsoft…" } else { "Sign in with Microsoft" };
        let ready = !self.signing_in && valid;
        if ui
            .add_enabled_ui(ready, |ui| theme::primary_cta(ui, label))
            .inner
            .clicked()
        {
            self.clear_errors();
            self.signing_in = true;
            self.worker.sign_in_microsoft(client_id);
        }
    }

    fn submit_login(&mut self) {
        let password = std::mem::take(&mut self.login_password);
        self.show_password = false;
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
    fn message_list(&mut self, ui: &mut egui::Ui, today: NaiveDate) {
        let c = Colors::of(ui);
        let typing = ui.ctx().egui_wants_keyboard_input();

        // Global list shortcuts when not typing in an input field.
        if !typing {
            if ui.input(|i| !i.modifiers.any() && i.key_pressed(egui::Key::Slash)) {
                self.focus_search = true;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Questionmark)) {
                self.shortcuts_open = !self.shortcuts_open;
            }
            if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                if !self.list_search.is_empty() {
                    self.list_search.clear();
                    self.rebuild_filtered();
                } else if !self.inbox.checked.is_empty() {
                    self.inbox.checked.clear();
                }
            }
        }

        // Sticky top search & filter header
        egui::Panel::top("list_header")
            .frame(egui::Frame::new().inner_margin(egui::Margin { left: 10, right: 10, top: 10, bottom: 6 }))
            .show(ui, |ui| {
                // Search pill input
                let search_id = ui.make_persistent_id("inbox_quick_search");
                let mut search_changed = false;
                egui::Frame::new()
                    .fill(c.bg_input)
                    .stroke(egui::Stroke::new(1.0, c.border_subtle))
                    .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let (ic_rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                            icons::paint(ui.painter(), ic_rect, Icon::Search, c.text_muted);

                            let clear_w = if self.list_search.is_empty() { 0.0 } else { 22.0 };
                            let edit = ui.add(
                                egui::TextEdit::singleline(&mut self.list_search)
                                    .id(search_id)
                                    .frame(egui::Frame::NONE)
                                    .hint_text(egui::RichText::new("Filter inbox… (/)").color(c.text_muted))
                                    .desired_width((ui.available_width() - clear_w).max(60.0)),
                            );
                            if self.focus_search {
                                edit.request_focus();
                                self.focus_search = false;
                            }
                            if edit.changed() {
                                search_changed = true;
                            }
                            if !self.list_search.is_empty()
                                && theme::icon_button_sized(ui, Icon::Close, 20.0, 11.0, "Clear search (Esc)", ButtonVariant::Ghost)
                                    .clicked()
                            {
                                self.list_search.clear();
                                search_changed = true;
                            }
                        });
                    });

                ui.add_space(7.0);

                // Segmented filter tabs
                let mut next_filter = self.list_filter;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 4.0);
                    let tabs: &[(ListFilter, &str, usize, bool)] = &[
                        (ListFilter::All, "All", self.inbox.visible.len(), true),
                        (ListFilter::Unread, "Unread", self.inbox.unread_count, true),
                        (ListFilter::Highlighted, "Important", self.inbox.highlight_count, self.inbox.highlight_count > 0),
                        (ListFilter::Hidden, "Hidden", self.inbox.hidden_count, self.inbox.hidden_count > 0),
                    ];
                    for &(kind, label, count, show) in tabs {
                        if !show {
                            continue;
                        }
                        let active = self.list_filter == kind;
                        let pill_fill = if active {
                            match kind {
                                ListFilter::Highlighted => c.warning_soft,
                                _ => c.accent_soft,
                            }
                        } else {
                            egui::Color32::TRANSPARENT
                        };
                        let pill_stroke = if active {
                            match kind {
                                ListFilter::Highlighted => c.warning_border,
                                _ => c.accent_border,
                            }
                        } else {
                            egui::Color32::TRANSPARENT
                        };
                        let fg = if active {
                            match kind {
                                ListFilter::Highlighted => c.warning,
                                _ => c.accent,
                            }
                        } else {
                            c.text_secondary
                        };
                        let resp = egui::Frame::new()
                            .fill(pill_fill)
                            .stroke(egui::Stroke::new(1.0, pill_stroke))
                            .corner_radius(egui::CornerRadius::same(7))
                            .inner_margin(egui::Margin::symmetric(8, 3))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0;
                                    ui.add(
                                        egui::Label::new(if active {
                                            theme::semibold(label, 12.0, fg)
                                        } else {
                                            egui::RichText::new(label).size(12.0).color(fg)
                                        })
                                        .selectable(false),
                                    );
                                    if count > 0 {
                                        let badge_col = if active { fg } else { c.text_muted };
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(count.to_string())
                                                    .font(theme::font_semibold(10.5))
                                                    .color(badge_col),
                                            )
                                            .selectable(false),
                                        );
                                    }
                                });
                            })
                            .response
                            .interact(egui::Sense::click());
                        if resp.clicked() {
                            next_filter = kind;
                        }
                    }
                });

                if next_filter != self.list_filter || search_changed {
                    self.list_filter = next_filter;
                    self.rebuild_filtered();
                }

                // Contextual bulk selection bar (shown only when >= 1 message is checked)
                let checked_n = self.inbox.checked.len();
                if checked_n > 0 {
                    ui.add_space(7.0);
                    egui::Frame::new()
                        .fill(c.accent_soft)
                        .stroke(egui::Stroke::new(1.0, c.accent_border))
                        .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(theme::semibold(format!("{checked_n} selected"), 12.5, c.accent));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    if theme::button(ui, Some(Icon::Trash), "Delete", ButtonVariant::DangerSolid)
                                        .on_hover_text("Move checked emails to Trash")
                                        .clicked()
                                    {
                                        self.trash_checked();
                                    }
                                    if theme::button(ui, None, "Clear", ButtonVariant::Ghost).clicked() {
                                        self.inbox.checked.clear();
                                    }
                                });
                            });
                        });
                }
            });

        // Bottom list footer with hairline border
        let filtered_len = self.inbox.filtered.len();
        egui::Panel::bottom("list_footer")
            .frame(egui::Frame::new().fill(c.bg_sidebar).inner_margin(egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let loaded = self.inbox.messages.len();
                    if self.all_accounts {
                        let n = self.inbox.account_count();
                        let s = if n == 1 { "" } else { "s" };
                        ui.label(
                            egui::RichText::new(format!("{} · {n} account{s}", theme::fmt_count(loaded)))
                                .size(12.0)
                                .color(c.text_muted),
                        )
                        .on_hover_text(format!("The newest {ALL_ACCOUNTS_PAGE} INBOX emails from each account"));
                    } else {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} of {}",
                                theme::fmt_count(loaded),
                                theme::fmt_count(self.inbox.total)
                            ))
                            .size(12.0)
                            .color(c.text_muted),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if filtered_len > 0 {
                            let all_checked = self
                                .inbox
                                .filtered
                                .iter()
                                .all(|&i| self.inbox.checked.contains(&key(&self.inbox.messages[i])));
                            let sel_label = if all_checked { "Unselect all" } else { "Select all" };
                            if theme::button(ui, None, sel_label, ButtonVariant::Ghost).clicked() {
                                if all_checked {
                                    for &i in &self.inbox.filtered {
                                        self.inbox.checked.remove(&key(&self.inbox.messages[i]));
                                    }
                                } else {
                                    for &i in &self.inbox.filtered {
                                        self.inbox.checked.insert(key(&self.inbox.messages[i]));
                                    }
                                }
                            }
                        }
                        if !self.all_accounts && loaded < self.inbox.total {
                            let label = format!("Load {} more", self.config.page_size);
                            if theme::button(ui, None, &label, ButtonVariant::Secondary).clicked() {
                                self.load_older();
                            }
                        }
                    });
                });
            });

        if filtered_len == 0 {
            ui.vertical_centered(|ui| {
                ui.add_space(64.0);
                if self.busy() && self.inbox.messages.is_empty() {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(theme::semibold("Loading inbox…", 14.0, c.text_primary));
                } else {
                    rich_ui::paint_empty_illustration(ui, 56.0, Icon::Inbox);
                    ui.add_space(12.0);
                    let msg = if !self.list_search.trim().is_empty() {
                        "No messages match your search"
                    } else {
                        match self.list_filter {
                            ListFilter::Unread => "All caught up — no unread mail",
                            ListFilter::Highlighted => "No highlighted messages",
                            ListFilter::Hidden => "No hidden messages",
                            ListFilter::All => "Your inbox is empty",
                        }
                    };
                    ui.label(theme::semibold(msg, 13.5, c.text_secondary));
                    if !self.list_search.trim().is_empty() || self.list_filter != ListFilter::All {
                        ui.add_space(8.0);
                        if theme::button(ui, None, "Reset filter", ButtonVariant::Secondary).clicked() {
                            self.list_search.clear();
                            self.list_filter = ListFilter::All;
                            self.rebuild_filtered();
                        }
                    }
                }
            });
            return;
        }

        // Up/Down & j/k move selection within the filtered view; Delete trashes; x toggles check.
        let step = ui.input(|i| {
            let down = i.key_pressed(egui::Key::ArrowDown)
                || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::J));
            let up = i.key_pressed(egui::Key::ArrowUp)
                || (!typing && !i.modifiers.any() && i.key_pressed(egui::Key::K));
            down as i32 - up as i32
        });
        if !typing
            && ui.input(|i| i.key_pressed(egui::Key::Delete))
            && let Some(k) = self.inbox.selected.clone()
        {
            self.trash_message(k);
            return;
        }
        if !typing
            && ui.input(|i| !i.modifiers.any() && i.key_pressed(egui::Key::X))
            && let Some(k) = self.inbox.selected.clone()
        {
            if !self.inbox.checked.remove(&k) {
                self.inbox.checked.insert(k);
            }
        }

        let mut scroll_to = None;
        let mut selection_changed = false;
        if step != 0 && !typing {
            let pos = self.inbox.selected.as_ref().and_then(|sel| {
                self.inbox.filtered.iter().position(|&i| {
                    let m = &self.inbox.messages[i];
                    m.uid == sel.1 && m.account == sel.0
                })
            });
            let next = match pos {
                Some(p) => (p as i32 + step).clamp(0, filtered_len as i32 - 1) as usize,
                None => 0,
            };
            self.inbox.selected = Some(key(&self.inbox.messages[self.inbox.filtered[next]]));
            scroll_to = Some(next);
            selection_changed = true;
        }

        let mut area = egui::ScrollArea::vertical().auto_shrink(false);
        if let Some(row) = scroll_to {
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
        let any_checked = !self.inbox.checked.is_empty();
        let mut quick_trash: Option<MsgKey> = None;
        area.id_salt("message_list_scroll")
            .show_rows(ui, ROW_HEIGHT, filtered_len, |ui, rows| {
                for row in rows {
                    let i = self.inbox.filtered[row];
                    let msg = &self.inbox.messages[i];
                    let verdict = &self.inbox.verdicts[i];
                    let first_rule = verdict
                        .matched
                        .first()
                        .and_then(|&r| self.config.rules.get(r))
                        .map(|r| r.display_name());
                    let selected = self
                        .inbox
                        .selected
                        .as_ref()
                        .is_some_and(|sel| sel.1 == msg.uid && sel.0 == msg.account);
                    let was_checked = any_checked && self.inbox.checked.contains(&key(msg));
                    let mut checked = was_checked;
                    match message_row(
                        ui,
                        msg,
                        verdict,
                        first_rule.as_deref(),
                        selected,
                        &mut checked,
                        any_checked,
                        show_account,
                        today,
                    ) {
                        RowAction::Select => {
                            self.inbox.selected = Some(key(msg));
                            selection_changed = true;
                        }
                        RowAction::QuickTrash => {
                            quick_trash = Some(key(msg));
                        }
                        RowAction::None => {}
                    }
                    if checked && !was_checked {
                        self.inbox.checked.insert(key(msg));
                    } else if !checked && was_checked {
                        self.inbox.checked.remove(&key(msg));
                    }
                }
            });
        if let Some(k) = quick_trash {
            self.trash_message(k);
        } else if selection_changed {
            self.ensure_selected_body();
        }
    }

    fn reading_pane(&self, ui: &mut egui::Ui) -> Option<PaneAction> {
        let c = Colors::of(ui);
        let Some(i) = self.inbox.selected.as_ref().and_then(|k| self.inbox.find(k)) else {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.36).max(40.0));
                rich_ui::paint_empty_illustration(ui, 68.0, Icon::Mail);
                ui.add_space(16.0);
                ui.label(theme::semibold("Select a message to read", 16.0, c.text_primary));
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("Gatekeep opens your inbox read-only — messages are never marked as read.")
                        .size(13.0)
                        .color(c.text_muted),
                );
                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    let row_w = 390.0;
                    let pad = ((ui.available_width() - row_w) * 0.5).max(0.0);
                    ui.add_space(pad);
                    for (k, desc) in [("j / k", "Navigate"), ("x", "Select"), ("/", "Filter"), ("Del", "Trash"), ("?", "Help")] {
                        theme::keycap(ui, k);
                        ui.label(egui::RichText::new(desc).size(12.0).color(c.text_muted));
                        ui.add_space(6.0);
                    }
                });
            });
            return None;
        };

        let msg = &self.inbox.messages[i];
        let account = msg.account.as_str();
        let provider = self.provider_of(account);
        let mut action = None;

        // Clean top action bar for the active message (wraps cleanly on narrow panes)
        egui::Panel::top("reading_action_bar")
            .frame(egui::Frame::new().fill(c.bg_canvas).inner_margin(egui::Margin::symmetric(20, 9)))
            .show(ui, |ui| {
                let compact_pane = ui.available_width() < 640.0;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 5.0);
                    if theme::button(
                        ui,
                        Some(Icon::Trash),
                        if compact_pane { "" } else { "Delete" },
                        ButtonVariant::DangerGhost,
                    )
                    .on_hover_text("Move this email to Trash (Delete key)")
                    .clicked()
                    {
                        action = Some(PaneAction::Trash(key(msg)));
                    }

                    let summary = self.ai.summaries.get(&key(msg));
                    let sum_label = if compact_pane {
                        "AI"
                    } else if summary.is_some() {
                        "Re-summarize"
                    } else {
                        "Summarize"
                    };
                    if ui
                        .add_enabled_ui(msg.body_loaded, |ui| {
                            theme::button(ui, Some(Icon::Sparkles), sum_label, ButtonVariant::Ai)
                        })
                        .inner
                        .on_hover_text("Ask Ollama for a concise summary of this email")
                        .on_disabled_hover_text("Waiting for message body to load…")
                        .clicked()
                    {
                        action = Some(PaneAction::Summarize(key(msg)));
                    }

                    if let Some(from) = &msg.from
                        && theme::button(
                            ui,
                            Some(Icon::Sliders),
                            if compact_pane { "" } else { "Create rule" },
                            ButtonVariant::Ghost,
                        )
                        .on_hover_text(format!("Create a filter rule matching {}", from.email))
                        .clicked()
                    {
                        action = Some(PaneAction::CreateRuleFrom(from.email.clone()));
                    }

                    theme::vdivider(ui, 20.0);

                    if provider == Provider::Gmail
                        && let Some(url) = msg.web_url(Some(account))
                        && theme::button(
                            ui,
                            Some(Icon::ExternalLink),
                            if compact_pane { "" } else { "Gmail" },
                            ButtonVariant::Ghost,
                        )
                        .on_hover_text("Open this message in Gmail on the web")
                        .clicked()
                    {
                        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
                    }

                    if let Some(from) = &msg.from {
                        let blocked_by = self.blocked_matcher.blocked_by(&from.email);
                        if ui
                            .add_enabled_ui(blocked_by.is_none(), |ui| {
                                theme::button(
                                    ui,
                                    Some(Icon::Ban),
                                    if compact_pane { "" } else { "Block sender" },
                                    ButtonVariant::Ghost,
                                )
                            })
                            .inner
                            .on_hover_text(
                                "Move all existing and future mail from this sender to Trash in every account",
                            )
                            .on_disabled_hover_text(format!(
                                "Already blocked by \"{}\"",
                                blocked_by.unwrap_or_default()
                            ))
                            .clicked()
                        {
                            action = Some(PaneAction::Block(from.email.clone()));
                        }

                        if let Some(domain) = filter::domain_of(&from.email) {
                            let domain_blocked = self.blocked_matcher.domain_blocked_by(&domain);
                            if ui
                                .add_enabled_ui(domain_blocked.is_none(), |ui| {
                                    theme::button(
                                        ui,
                                        Some(Icon::Globe),
                                        if compact_pane { "" } else { "Block domain" },
                                        ButtonVariant::Ghost,
                                    )
                                })
                                .inner
                                .on_hover_text(format!(
                                    "Move all existing and future mail from any address at {domain} to Trash"
                                ))
                                .on_disabled_hover_text(format!(
                                    "Already blocked by \"{}\"",
                                    domain_blocked.unwrap_or_default()
                                ))
                                .clicked()
                            {
                                action = Some(PaneAction::Block(domain));
                            }
                        }

                        let more_btn = theme::icon_button(
                            ui,
                            Icon::MoreHorizontal,
                            "More sender actions",
                            ButtonVariant::Ghost,
                        );
                        egui::Popup::menu(&more_btn)
                            .id(ui.make_persistent_id(("sender_more", account, msg.uid)))
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
                            .show(|ui| {
                                ui.set_min_width(210.0);
                                if theme::button(
                                    ui,
                                    Some(Icon::Copy),
                                    "Copy sender email",
                                    ButtonVariant::Ghost,
                                )
                                .clicked()
                                {
                                    action = Some(PaneAction::CopyEmail(from.email.clone()));
                                }
                                if theme::button(
                                    ui,
                                    Some(Icon::Filter),
                                    "Review sender deletion…",
                                    ButtonVariant::Ghost,
                                )
                                .on_hover_text(format!("Open Bulk delete pre-filled for {}", from.email))
                                .clicked()
                                {
                                    action = Some(PaneAction::ReviewFrom(account.to_owned(), from.email.clone()));
                                }
                                ui.separator();
                                if theme::button(
                                    ui,
                                    Some(Icon::Trash),
                                    "Delete all from sender",
                                    ButtonVariant::DangerGhost,
                                )
                                .on_hover_text(format!("Move every email from {} in {account} to Trash", from.email))
                                .clicked()
                                {
                                    action = Some(PaneAction::DeleteFrom(account.to_owned(), from.email.clone()));
                                }
                            });
                    }
                });
            });

        // Main scrollable reading view
        egui::ScrollArea::vertical()
            .id_salt(("body", account, msg.uid))
            .auto_shrink(false)
            .show(ui, |ui| {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(24, 18))
                    .show(ui, |ui| {
                        let content_w = ui.available_width().min(820.0);
                        ui.set_max_width(content_w);

                        // Message Header Card
                        theme::card(ui).inner_margin(20.0).show(ui, |ui| {
                            ui.set_width(ui.available_width());

                            // Subject + Status/Rule pills
                            let subject = if msg.subject.is_empty() { "(no subject)" } else { &msg.subject };
                            ui.add(egui::Label::new(theme::semibold(subject, 20.5, c.text_primary)).wrap().selectable(true));

                            let verdict = &self.inbox.verdicts[i];
                            if msg.unread || !verdict.matched.is_empty() {
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                                    if msg.unread {
                                        theme::badge_pill(ui, "Unread", c.accent_soft, c.accent);
                                    }
                                    for &r in &verdict.matched {
                                        if let Some(rule) = self.config.rules.get(r) {
                                            let (bg, fg) = match rule.action {
                                                RuleAction::Highlight => (c.warning_soft, c.warning),
                                                RuleAction::LowPriority => (c.bg_hover, c.text_muted),
                                                RuleAction::Hide => (c.danger_soft, c.danger),
                                            };
                                            theme::badge_pill(ui, &rule.display_name(), bg, fg);
                                        }
                                    }
                                });
                            }

                            ui.add_space(14.0);
                            theme::hdivider(ui);
                            ui.add_space(14.0);

                            // Sender row: Avatar, Name + copyable email, Date + relative time (responsive so it never overlaps)
                            let card_avail = ui.available_width();
                            let side_by_side = card_avail >= 390.0;
                            ui.horizontal(|ui| {
                                let name = msg.from.as_ref().map_or("(unknown sender)", |a| a.short());
                                let (avatar, _) = ui.allocate_exact_size(egui::vec2(42.0, 42.0), egui::Sense::hover());
                                theme::paint_avatar(ui.painter(), avatar, name, c.dark);
                                ui.add_space(10.0);

                                let date_reserve = if side_by_side && msg.date.is_some() { 172.0 } else { 0.0 };
                                let sender_max_w = (card_avail - 58.0 - date_reserve).max(90.0);
                                ui.vertical(|ui| {
                                    ui.set_max_width(sender_max_w);
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.add(
                                        egui::Label::new(theme::semibold(name, 14.5, c.text_primary))
                                            .truncate()
                                            .selectable(true),
                                    );
                                    if let Some(from) = &msg.from {
                                        let email_resp = ui
                                            .add(
                                                egui::Label::new(
                                                    egui::RichText::new(&from.email).size(12.5).color(c.text_muted),
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click()),
                                            )
                                            .on_hover_text("Click to copy email address");
                                        if email_resp.clicked() {
                                            action = Some(PaneAction::CopyEmail(from.email.clone()));
                                        }
                                    }
                                });

                                if side_by_side && let Some(date) = msg.date {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                                ui.label(
                                                    egui::RichText::new(date.format("%a, %e %b %Y · %H:%M").to_string())
                                                        .size(12.5)
                                                        .color(c.text_secondary),
                                                );
                                            });
                                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                                                ui.label(
                                                    egui::RichText::new(relative_time(date))
                                                        .size(11.5)
                                                        .color(c.text_muted),
                                                );
                                            });
                                        });
                                    });
                                }
                            });
                            if !side_by_side && let Some(date) = msg.date {
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}  ·  {}",
                                        date.format("%a, %e %b %Y · %H:%M"),
                                        relative_time(date)
                                    ))
                                    .size(12.0)
                                    .color(c.text_muted),
                                );
                            }

                            let recipients = [("To", join(&msg.to)), ("Cc", join(&msg.cc))];
                            if self.all_accounts || recipients.iter().any(|(_, v)| !v.is_empty()) {
                                ui.add_space(12.0);
                                egui::Grid::new("headers").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
                                    if self.all_accounts {
                                        ui.label(egui::RichText::new("Account").size(12.0).color(c.text_muted));
                                        ui.label(
                                            egui::RichText::new(format!("{account} ({})", provider.name()))
                                                .size(12.5)
                                                .color(c.text_secondary),
                                        );
                                        ui.end_row();
                                    }
                                    for (name, value) in recipients {
                                        if !value.is_empty() {
                                            ui.label(egui::RichText::new(name).size(12.0).color(c.text_muted));
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(value).size(12.5).color(c.text_secondary),
                                                )
                                                .wrap()
                                                .selectable(true),
                                            );
                                            ui.end_row();
                                        }
                                    }
                                });
                            }
                        });

                        // AI Summary card (violet-tinted, left accent strip)
                        if let Some(t) = self.ai.summaries.get(&key(msg)) {
                            ui.add_space(14.0);
                            let card_resp = egui::Frame::new()
                                .fill(c.ai_soft)
                                .stroke(egui::Stroke::new(1.0, c.ai_border))
                                .corner_radius(egui::CornerRadius::same(theme::CARD_RADIUS))
                                .inner_margin(egui::Margin { left: 18, right: 16, top: 14, bottom: 14 })
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        let (ic, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                        icons::paint(ui.painter(), ic, Icon::Sparkles, c.ai);
                                        ui.label(theme::semibold("AI Summary", 13.5, c.ai));
                                        if !t.model.is_empty() {
                                            theme::badge_pill(ui, &t.model, c.bg_surface, c.text_muted);
                                        }
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if t.active() {
                                                if theme::button(ui, Some(Icon::Stop), "Stop", ButtonVariant::DangerSoft)
                                                    .clicked()
                                                {
                                                    action = Some(PaneAction::StopAi(t.job));
                                                }
                                            } else if !t.text.is_empty()
                                                && theme::button(ui, Some(Icon::Copy), "Copy", ButtonVariant::Ghost).clicked()
                                            {
                                                ui.ctx().copy_text(t.tidied.clone());
                                            }
                                        });
                                    });
                                    ui.add_space(8.0);
                                    if ai_text_ui(ui, t) {
                                        action = Some(PaneAction::AiSettings);
                                    }
                                });
                            let r = card_resp.response.rect;
                            let strip = egui::Rect::from_min_size(
                                r.left_top() + egui::vec2(0.0, 10.0),
                                egui::vec2(3.0, (r.height() - 20.0).max(8.0)),
                            );
                            ui.painter().rect_filled(strip, egui::CornerRadius::same(2), c.ai);
                        }

                        // Message Body Surface
                        ui.add_space(14.0);
                        theme::card(ui).inner_margin(egui::Margin::symmetric(22, 20)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            if !msg.body_loaded {
                                rich_ui::render_body_skeleton(ui);
                            } else if msg.body.trim().is_empty() {
                                ui.horizontal(|ui| {
                                    let (ic, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                                    icons::paint(ui.painter(), ic, Icon::AlertTriangle, c.text_muted);
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(format!(
                                                "No text body was downloaded. Messages over 1 MB (usually large attachments) are listed from their headers only; open it in {} to read it.",
                                                provider.name()
                                            ))
                                            .size(13.5)
                                            .color(c.text_muted),
                                        )
                                        .wrap(),
                                    );
                                });
                            } else {
                                rich_ui::render_email_body(ui, &msg.body);
                            }
                        });
                    });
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
        egui::Window::new("Bulk delete emails")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(480.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.label(
                    egui::RichText::new(format!(
                        "Search all of {account} (not just loaded mail) and move matching messages to {}'s {}.",
                        provider.name(),
                        provider.trash_name()
                    ))
                    .size(13.0)
                    .color(c.text_muted),
                );
                ui.add_space(10.0);

                theme::subtle_card(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let f = &mut self.delete.filter;
                    egui::Grid::new("delete_filter").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                        ui.label(theme::semibold("From", 12.5, c.text_secondary));
                        ui.add(
                            egui::TextEdit::singleline(&mut f.from)
                                .hint_text("address or domain, e.g. newsletter@shop.com")
                                .margin(egui::Margin::symmetric(8, 6))
                                .desired_width(300.0),
                        );
                        ui.end_row();

                        ui.label(theme::semibold("Subject", 12.5, c.text_secondary));
                        ui.add(
                            egui::TextEdit::singleline(&mut f.subject)
                                .hint_text("contains text")
                                .margin(egui::Margin::symmetric(8, 6))
                                .desired_width(300.0),
                        );
                        ui.end_row();

                        ui.label(theme::semibold("Older than", 12.5, c.text_secondary));
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.add(egui::DragValue::new(&mut f.older_than_days).range(0..=36500).suffix(" d"));
                            for (days, lbl) in [(0, "Any"), (30, "30d"), (90, "90d"), (365, "1y")] {
                                let v = if f.older_than_days == days {
                                    ButtonVariant::Secondary
                                } else {
                                    ButtonVariant::Ghost
                                };
                                if theme::button(ui, None, lbl, v).clicked() {
                                    f.older_than_days = days;
                                }
                            }
                        });
                        ui.end_row();

                        if provider == Provider::Gmail {
                            ui.label(theme::semibold("Gmail query", 12.5, c.text_secondary));
                            ui.add(
                                egui::TextEdit::singleline(&mut f.raw)
                                    .hint_text("optional, e.g. has:attachment larger:5M")
                                    .margin(egui::Margin::symmetric(8, 6))
                                    .desired_width(300.0),
                            );
                            ui.end_row();
                        }

                        ui.label("");
                        ui.checkbox(&mut f.inbox_only, "Only search inside INBOX");
                        ui.end_row();
                    });
                });

                ui.add_space(10.0);
                let search = self.delete.filter.search(provider);
                ui.horizontal(|ui| {
                    let find = ui
                        .add_enabled_ui(search.is_some(), |ui| {
                            theme::button(ui, Some(Icon::Search), "Find matching emails", ButtonVariant::Primary)
                        })
                        .inner;
                    if find.clicked() {
                        self.delete.result = None;
                        send = search
                            .clone()
                            .map(|search| (Command::Search { account: account.clone(), search }, "Searching…"));
                    }
                    ui.add_space(4.0);
                    match &search {
                        Some(s) => ui.add(
                            egui::Label::new(
                                egui::RichText::new(s.describe(provider))
                                    .monospace()
                                    .size(11.5)
                                    .color(c.text_muted),
                            )
                            .truncate(),
                        ),
                        None => ui.label(
                            egui::RichText::new("Enter at least one criterion above.")
                                .size(12.0)
                                .color(c.text_muted),
                        ),
                    };
                });

                if let Some(r) = &self.delete.result {
                    ui.add_space(10.0);
                    theme::hdivider(ui);
                    ui.add_space(10.0);
                    if Some(&r.search) != search.as_ref() {
                        ui.label(
                            egui::RichText::new("Filter changed — click Find matching emails again before deleting.")
                                .size(12.5)
                                .color(c.warning),
                        );
                    } else if r.count == 0 {
                        ui.label(theme::semibold("No matching emails found.", 13.5, c.text_secondary));
                    } else {
                        let s = if r.count == 1 { "" } else { "s" };
                        ui.horizontal(|ui| {
                            theme::badge_pill(
                                ui,
                                &format!("{} email{s} matched", theme::fmt_count(r.count)),
                                c.danger_soft,
                                c.danger,
                            );
                            ui.label(egui::RichText::new("Most recent sample:").size(12.0).color(c.text_muted));
                        });
                        if !r.sample.is_empty() {
                            ui.add_space(6.0);
                            let today = Local::now().date_naive();
                            theme::subtle_card(ui).inner_margin(10.0).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                for m in &r.sample {
                                    let date = m.date.map(|d| short_date(d, today)).unwrap_or_default();
                                    let from = m.from.as_ref().map_or("?", |a| a.short());
                                    let subject = if m.subject.is_empty() { "(no subject)" } else { &m.subject };
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new(date).size(11.5).color(c.text_muted));
                                        ui.label(theme::semibold(from, 12.5, c.text_primary));
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(subject).size(12.5).color(c.text_secondary),
                                            )
                                            .truncate(),
                                        );
                                    });
                                }
                            });
                        }
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            let cta = format!(
                                "Move {} email{s} to {}",
                                theme::fmt_count(r.count),
                                provider.trash_name()
                            );
                            if theme::button(ui, Some(Icon::Trash), &cta, ButtonVariant::DangerSolid).clicked() {
                                let cmd = Command::TrashMatching { account: account.clone(), search: r.search.clone() };
                                send = Some((cmd, "Moving to Trash…"));
                            }
                        });
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(match provider {
                                Provider::Gmail => "Gmail keeps Trash for 30 days before permanently deleting it.",
                                Provider::Outlook => "You can restore them from Deleted Items until emptied.",
                            })
                            .size(11.5)
                            .color(c.text_muted),
                        );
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
        let mut trigger_sweep = false;
        egui::Window::new("Blocked senders")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_max_width(290.0);
                        ui.label(
                            egui::RichText::new("Blocked addresses and domains are moved to Trash on every refresh across all accounts.")
                                .size(12.5)
                                .color(c.text_muted),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let has_blocked = !self.config.blocked_senders.is_empty();
                        if ui
                            .add_enabled_ui(has_blocked, |ui| {
                                theme::button(ui, Some(Icon::Sweep), "Sweep now", ButtonVariant::DangerSoft)
                            })
                            .inner
                            .on_hover_text("Trash all existing mail from blocked senders across every account")
                            .on_disabled_hover_text("No blocked senders yet")
                            .clicked()
                        {
                            trigger_sweep = true;
                        }
                    });
                });
                if self.config.auto_refresh_minutes == 0 {
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Tip: Auto-refresh is off, so automatic cleanup runs when you click Refresh.")
                            .size(11.5)
                            .color(c.warning),
                    );
                }

                ui.add_space(10.0);

                // Inline add sender bar
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.blocked.input)
                            .hint_text("news@shop.com or shop.com")
                            .margin(egui::Margin::symmetric(10, 6))
                            .desired_width(ui.available_width() - 88.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if theme::button(ui, Some(Icon::Plus), "Block", ButtonVariant::Primary).clicked() || enter {
                        match filter::validate_sender(&self.blocked.input) {
                            Ok(s) => add = Some(s),
                            Err(e) => self.blocked.input_error = Some(e),
                        }
                    }
                });
                if let Some(e) = self.blocked.input_error {
                    ui.add_space(3.0);
                    ui.colored_label(c.danger, e);
                }

                ui.add_space(10.0);
                theme::hdivider(ui);
                ui.add_space(10.0);

                if self.config.blocked_senders.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(16.0);
                        rich_ui::paint_empty_illustration(ui, 44.0, Icon::Shield);
                        ui.add_space(8.0);
                        ui.label(theme::semibold("No blocked senders yet", 13.5, c.text_secondary));
                        ui.label(
                            egui::RichText::new("Add an email address or a whole domain above.")
                                .size(12.0)
                                .color(c.text_muted),
                        );
                        ui.add_space(12.0);
                    });
                } else {
                    // Search + segmented tabs
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.blocked.search)
                                .hint_text("Search blocked list…")
                                .margin(egui::Margin::symmetric(8, 5))
                                .desired_width(210.0),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            for (tab, lbl) in [
                                (BlockedTab::Domains, "Domains"),
                                (BlockedTab::Addresses, "Addresses"),
                                (BlockedTab::All, "All"),
                            ] {
                                let v = if self.blocked.tab == tab {
                                    ButtonVariant::Secondary
                                } else {
                                    ButtonVariant::Ghost
                                };
                                if theme::button(ui, None, lbl, v).clicked() {
                                    self.blocked.tab = tab;
                                }
                            }
                        });
                    });
                    ui.add_space(8.0);

                    let needle = self.blocked.search.trim().to_lowercase();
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

                    let show_emails = matches!(self.blocked.tab, BlockedTab::All | BlockedTab::Addresses);
                    let show_domains = matches!(self.blocked.tab, BlockedTab::All | BlockedTab::Domains);
                    let empty = (!show_emails || self.blocked.cached_emails.is_empty())
                        && (!show_domains || self.blocked.cached_domains.is_empty());

                    if empty {
                        ui.label(
                            egui::RichText::new("No blocked entries match your filter.")
                                .size(12.5)
                                .color(c.text_muted),
                        );
                    } else {
                        egui::ScrollArea::vertical()
                            .max_height(260.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let groups: [(&str, bool, &Vec<(usize, String)>); 2] = [
                                    ("Email addresses", show_emails, &self.blocked.cached_emails),
                                    ("Domains", show_domains, &self.blocked.cached_domains),
                                ];
                                for (title, visible, list) in groups {
                                    if !visible || list.is_empty() {
                                        continue;
                                    }
                                    ui.horizontal(|ui| {
                                        ui.label(theme::semibold(title, 12.0, c.text_muted));
                                        theme::badge_pill(ui, &list.len().to_string(), c.bg_hover, c.text_secondary);
                                    });
                                    ui.add_space(4.0);
                                    for (i, sender) in list {
                                        theme::subtle_card(ui)
                                            .inner_margin(egui::Margin::symmetric(10, 6))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    let ic = if sender.contains('@') { Icon::Ban } else { Icon::Globe };
                                                    let (r, _) =
                                                        ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                                                    icons::paint(ui.painter(), r, ic, c.danger);
                                                    ui.label(
                                                        egui::RichText::new(sender).size(13.0).color(c.text_primary),
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            if theme::icon_button_sized(
                                                                ui,
                                                                Icon::Close,
                                                                22.0,
                                                                11.0,
                                                                "Unblock",
                                                                ButtonVariant::DangerGhost,
                                                            )
                                                            .clicked()
                                                            {
                                                                remove = Some(*i);
                                                            }
                                                        },
                                                    );
                                                });
                                            });
                                        ui.add_space(4.0);
                                    }
                                    ui.add_space(6.0);
                                }
                            });
                    }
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
        if trigger_sweep {
            let blocked = self.config.blocked_senders.clone();
            self.start_sweep(
                Command::TrashBlocked { blocked },
                "Deleting blocked mail…",
                "Deleting blocked mail",
                "Mail from blocked senders and domains is moved to Trash in every account.".into(),
            );
        }
    }

    /// Filter rules manager: create, edit, enable/disable, and delete local inbox rules
    /// with live match counts against the loaded messages.
    fn rules_window(&mut self, ctx: &egui::Context) {
        if !self.rules_dialog.open {
            return;
        }
        let mut open = self.rules_dialog.open;
        let mut dirty = false;
        let mut delete_idx: Option<usize> = None;

        // Precompute match counts for every existing rule from current verdicts.
        let mut match_counts = vec![0usize; self.config.rules.len()];
        for v in &self.inbox.verdicts {
            for &r in &v.matched {
                if let Some(slot) = match_counts.get_mut(r) {
                    *slot += 1;
                }
            }
        }

        egui::Window::new("Filter rules")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(540.0)
            .default_height(460.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_max_width(360.0);
                        ui.label(
                            egui::RichText::new("Rules run locally on your inbox to highlight, dim, or hide mail without touching the server.")
                                .size(12.5)
                                .color(c.text_muted),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.rules_dialog.adding
                            && theme::button(ui, Some(Icon::Plus), "New rule", ButtonVariant::Primary).clicked()
                        {
                            self.rules_dialog.adding = true;
                            self.rules_dialog.editing = None;
                            self.rules_dialog.draft = Rule::default();
                        }
                    });
                });

                ui.add_space(10.0);

                // Inline Add / Edit Rule Editor
                if self.rules_dialog.adding {
                    theme::subtle_card(ui).inner_margin(14.0).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let heading = if self.rules_dialog.editing.is_some() {
                            "Edit rule"
                        } else {
                            "New filter rule"
                        };
                        ui.label(theme::semibold(heading, 13.5, c.text_primary));
                        ui.add_space(8.0);

                        let d = &mut self.rules_dialog.draft;
                        egui::Grid::new("rule_editor_grid").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                            ui.label(theme::semibold("Name", 12.0, c.text_secondary));
                            ui.add(
                                egui::TextEdit::singleline(&mut d.name)
                                    .hint_text("optional label, e.g. Team, Newsletters")
                                    .margin(egui::Margin::symmetric(8, 5))
                                    .desired_width(340.0),
                            );
                            ui.end_row();

                            ui.label(theme::semibold("Match", 12.0, c.text_secondary));
                            ui.horizontal(|ui| {
                                egui::ComboBox::from_id_salt("rule_field")
                                    .selected_text(d.field.label())
                                    .width(105.0)
                                    .show_ui(ui, |ui| {
                                        for f in Field::ALL {
                                            ui.selectable_value(&mut d.field, f, f.label());
                                        }
                                    });
                                egui::ComboBox::from_id_salt("rule_kind")
                                    .selected_text(d.kind.label())
                                    .width(100.0)
                                    .show_ui(ui, |ui| {
                                        for k in MatchKind::ALL {
                                            ui.selectable_value(&mut d.kind, k, k.label());
                                        }
                                    });
                            });
                            ui.end_row();

                            ui.label(theme::semibold("Pattern", 12.0, c.text_secondary));
                            ui.add(
                                egui::TextEdit::singleline(&mut d.pattern)
                                    .hint_text("case-insensitive text, e.g. @contoso.com")
                                    .margin(egui::Margin::symmetric(8, 5))
                                    .desired_width(340.0),
                            );
                            ui.end_row();

                            ui.label(theme::semibold("Action", 12.0, c.text_secondary));
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                for a in RuleAction::ALL {
                                    let active = d.action == a;
                                    let v = if active {
                                        ButtonVariant::Primary
                                    } else {
                                        ButtonVariant::Secondary
                                    };
                                    if theme::button(ui, None, a.label(), v).clicked() {
                                        d.action = a;
                                    }
                                }
                            });
                            ui.end_row();
                        });

                        // Live match preview for the draft rule
                        let valid = !d.pattern.trim().is_empty();
                        let preview_matches = if valid {
                            let single = CompiledRules::compile(std::slice::from_ref(d));
                            self.inbox
                                .messages
                                .iter()
                                .filter(|m| !single.evaluate(m).matched.is_empty())
                                .count()
                        } else {
                            0
                        };

                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            if valid {
                                let s = if preview_matches == 1 { "" } else { "s" };
                                theme::badge_pill(
                                    ui,
                                    &format!("Matches {preview_matches} loaded message{s}"),
                                    c.accent_soft,
                                    c.accent,
                                );
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                let save_lbl = if self.rules_dialog.editing.is_some() {
                                    "Save changes"
                                } else {
                                    "Add rule"
                                };
                                if ui
                                    .add_enabled_ui(valid, |ui| {
                                        theme::button(ui, Some(Icon::Check), save_lbl, ButtonVariant::Primary)
                                    })
                                    .inner
                                    .clicked()
                                {
                                    let rule = self.rules_dialog.draft.clone();
                                    if let Some(idx) = self.rules_dialog.editing {
                                        if let Some(slot) = self.config.rules.get_mut(idx) {
                                            *slot = rule;
                                        }
                                    } else {
                                        self.config.rules.push(rule);
                                    }
                                    self.rules_dialog.adding = false;
                                    self.rules_dialog.editing = None;
                                    dirty = true;
                                }
                                if theme::button(ui, None, "Cancel", ButtonVariant::Ghost).clicked() {
                                    self.rules_dialog.adding = false;
                                    self.rules_dialog.editing = None;
                                }
                            });
                        });
                    });
                    ui.add_space(10.0);
                }

                theme::hdivider(ui);
                ui.add_space(10.0);

                if self.config.rules.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(24.0);
                        rich_ui::paint_empty_illustration(ui, 48.0, Icon::Sliders);
                        ui.add_space(10.0);
                        ui.label(theme::semibold("No filter rules yet", 14.0, c.text_secondary));
                        ui.label(
                            egui::RichText::new("Highlight VIP senders, dim newsletters, or hide noisy notifications.")
                                .size(12.5)
                                .color(c.text_muted),
                        );
                    });
                } else {
                    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                        for idx in 0..self.config.rules.len() {
                            let count = match_counts.get(idx).copied().unwrap_or(0);
                            let mut enabled = self.config.rules[idx].enabled;
                            let name = self.config.rules[idx].display_name();
                            let field_lbl = self.config.rules[idx].field.label();
                            let kind_lbl = self.config.rules[idx].kind.label();
                            let pattern = self.config.rules[idx].pattern.clone();
                            let action_val = self.config.rules[idx].action;

                            theme::subtle_card(ui).inner_margin(12.0).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    if theme::toggle_switch(ui, &mut enabled).changed() {
                                        self.config.rules[idx].enabled = enabled;
                                        dirty = true;
                                    }
                                    ui.add_space(4.0);
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 3.0;
                                        ui.horizontal(|ui| {
                                            ui.label(theme::semibold(
                                                &name,
                                                13.5,
                                                if enabled { c.text_primary } else { c.text_muted },
                                            ));
                                            let (abg, afg) = match action_val {
                                                RuleAction::Highlight => (c.warning_soft, c.warning),
                                                RuleAction::LowPriority => (c.bg_hover, c.text_secondary),
                                                RuleAction::Hide => (c.danger_soft, c.danger),
                                            };
                                            theme::badge_pill(ui, action_val.label(), abg, afg);
                                            if enabled && count > 0 {
                                                theme::badge_pill(
                                                    ui,
                                                    &format!("{count} matched"),
                                                    c.accent_soft,
                                                    c.accent,
                                                );
                                            }
                                        });
                                        ui.label(
                                            egui::RichText::new(format!("{field_lbl} {kind_lbl} \"{pattern}\""))
                                                .size(12.0)
                                                .color(c.text_muted),
                                        );
                                    });
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0;
                                        if theme::icon_button_sized(
                                            ui,
                                            Icon::Trash,
                                            26.0,
                                            13.0,
                                            "Delete rule",
                                            ButtonVariant::DangerGhost,
                                        )
                                        .clicked()
                                        {
                                            delete_idx = Some(idx);
                                        }
                                        if theme::button(ui, None, "Edit", ButtonVariant::Ghost).clicked() {
                                            self.rules_dialog.adding = true;
                                            self.rules_dialog.editing = Some(idx);
                                            self.rules_dialog.draft = self.config.rules[idx].clone();
                                        }
                                    });
                                });
                            });
                            ui.add_space(6.0);
                        }
                    });
                }
            });

        self.rules_dialog.open = open;
        if let Some(i) = delete_idx {
            self.config.rules.remove(i);
            if self.rules_dialog.editing == Some(i) {
                self.rules_dialog.adding = false;
                self.rules_dialog.editing = None;
            }
            dirty = true;
        }
        if dirty {
            self.rules_changed();
        }
    }

    fn shortcuts_window(&mut self, ctx: &egui::Context) {
        if !self.shortcuts_open {
            return;
        }
        let mut open = self.shortcuts_open;
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            open = false;
        }
        egui::Window::new("Keyboard shortcuts")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                let items = [
                    ("j / ↓", "Select next message"),
                    ("k / ↑", "Select previous message"),
                    ("x", "Toggle bulk-select on message"),
                    ("Delete", "Move selected message to Trash"),
                    ("/", "Focus inbox quick filter"),
                    ("r / F5", "Refresh inbox & sweep blocked"),
                    ("Esc", "Clear filter or bulk selection"),
                    ("?", "Toggle this shortcuts panel"),
                ];
                egui::Grid::new("shortcuts_grid").num_columns(2).spacing([18.0, 10.0]).show(ui, |ui| {
                    for (k, desc) in items {
                        theme::keycap(ui, k);
                        ui.label(egui::RichText::new(desc).size(13.0).color(c.text_primary));
                        ui.end_row();
                    }
                });
            });
        self.shortcuts_open = open;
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
        egui::Window::new("Inbox AI Report")
            .open(&mut open)
            .collapsible(false)
            .resizable(true)
            .default_width(600.0)
            .default_height(500.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                let listed = report.keys.len();
                let s = if listed == 1 { "" } else { "s" };
                ui.horizontal(|ui| {
                    if let Some(covered) = report.covered.filter(|&n| n < listed) {
                        theme::badge_pill(
                            ui,
                            &format!("Newest {covered} of {listed} emails"),
                            c.warning_soft,
                            c.warning,
                        );
                    } else {
                        theme::badge_pill(ui, &format!("{listed} email{s} covered"), c.ai_soft, c.ai);
                    }
                    if list_changed {
                        theme::badge_pill(ui, "Inbox updated since", c.warning_soft, c.warning);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if report.ai.active() {
                            stop = theme::button(ui, Some(Icon::Stop), "Stop", ButtonVariant::DangerSoft).clicked();
                        } else {
                            if !report.ai.text.is_empty()
                                && theme::button(ui, Some(Icon::Copy), "Copy", ButtonVariant::Ghost).clicked()
                            {
                                ui.ctx().copy_text(report.ai.tidied.clone());
                            }
                            rewrite = theme::button(
                                ui,
                                Some(Icon::Refresh),
                                &format!("Rewrite ({listed_count})"),
                                ButtonVariant::Ai,
                            )
                            .on_hover_text("Generate a fresh report on the currently listed emails")
                            .clicked();
                        }
                    });
                });
                ui.add_space(8.0);
                theme::hdivider(ui);
                ui.add_space(10.0);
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
        egui::Window::new("Ollama AI settings")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(460.0)
            .show(ctx, |ui| {
                let c = Colors::of(ui);
                ui.label(
                    egui::RichText::new("Summaries and inbox briefings run locally via Ollama. Email text is sent only to the endpoint below.")
                        .size(12.5)
                        .color(c.text_muted),
                );
                ui.add_space(10.0);

                theme::subtle_card(ui).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let o = &mut self.config.ollama;
                    egui::Grid::new("ollama_settings").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                        ui.label(theme::semibold("Server URL", 12.5, c.text_secondary));
                        let url = ui.add(
                            egui::TextEdit::singleline(&mut o.url)
                                .hint_text(ollama::DEFAULT_URL)
                                .margin(egui::Margin::symmetric(8, 6))
                                .desired_width(290.0),
                        );
                        if url.lost_focus() {
                            if o.url.trim().is_empty() {
                                o.url = ollama::DEFAULT_URL.into();
                            }
                            save = true;
                            check = true;
                        }
                        ui.end_row();

                        ui.label(theme::semibold("Model", 12.5, c.text_secondary));
                        ui.horizontal(|ui| {
                            let installed = match &self.ai.models {
                                Some(Ok(m)) => m.clone(),
                                _ => Vec::new(),
                            };
                            let first = "First installed (auto)";
                            let before = o.model.clone();
                            egui::ComboBox::from_id_salt("ollama_model")
                                .selected_text(if o.model.is_empty() { first } else { o.model.as_str() })
                                .width(240.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut o.model, String::new(), first);
                                    for m in &installed {
                                        ui.selectable_value(&mut o.model, m.clone(), m);
                                    }
                                });
                            save |= o.model != before;
                            check |= theme::icon_button(
                                ui,
                                Icon::Refresh,
                                "Refresh installed models",
                                ButtonVariant::Ghost,
                            )
                            .clicked();
                        });
                        ui.end_row();
                    });
                });

                ui.add_space(10.0);
                if self.ai.checking_models {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(egui::RichText::new("Checking Ollama server…").size(12.5).color(c.text_muted));
                    });
                } else {
                    let o = &self.config.ollama;
                    match &self.ai.models {
                        Some(Ok(m)) if m.is_empty() => {
                            ui.horizontal(|ui| {
                                theme::badge_pill(ui, "No models", c.warning_soft, c.warning);
                                ui.label(
                                    egui::RichText::new("Run `ollama pull llama3.2` in your terminal.")
                                        .size(12.0)
                                        .color(c.text_secondary),
                                );
                            });
                        }
                        Some(Ok(m)) => {
                            if !o.model.is_empty() && !m.contains(&o.model) {
                                theme::badge_pill(
                                    ui,
                                    &format!("{} is not installed", o.model),
                                    c.warning_soft,
                                    c.warning,
                                );
                            } else {
                                let s = if m.len() == 1 { "" } else { "s" };
                                theme::badge_pill(
                                    ui,
                                    &format!("Connected · {} model{s} ready", m.len()),
                                    c.success_soft,
                                    c.success,
                                );
                            }
                        }
                        Some(Err(e)) => {
                            ui.colored_label(c.danger, e);
                            ui.add_space(4.0);
                            ui.hyperlink_to(
                                egui::RichText::new("Download Ollama ↗").size(12.5).color(c.accent),
                                "https://ollama.com/download",
                            );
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
            let c = Colors::of(ui);
            ui.set_width(400.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::Sweep, c.accent);
                ui.label(theme::semibold(&sweep.title, 17.0, c.text_primary));
            });
            ui.add_space(12.0);
            ui.add(
                egui::ProgressBar::new(sweep.fraction)
                    .show_percentage()
                    .animate(true)
                    .corner_radius(egui::CornerRadius::same(6)),
            );
            ui.add_space(8.0);
            ui.label(egui::RichText::new(&sweep.text).size(13.0).color(c.text_primary));
            ui.label(egui::RichText::new(&sweep.note).size(12.0).color(c.text_muted));
        });
    }

    /// Ask before moving the whole account to Trash. The user must type the
    /// address, so this can't happen by a stray click or Enter key.
    fn wipe_confirm_window(&mut self, ctx: &egui::Context) {
        let Some(confirm) = &mut self.wipe else { return };
        let mut decision = None;
        egui::Modal::new(egui::Id::unique("wipe_confirm")).show(ctx, |ui| {
            let c = Colors::of(ui);
            ui.set_max_width(430.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::AlertTriangle, c.danger);
                ui.label(theme::semibold("Delete all email in this account?", 17.0, c.text_primary));
            });
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!(
                    "Every email in {} will be moved to Trash across the entire account, not only INBOX.",
                    confirm.account
                ))
                .size(13.0)
                .color(c.text_secondary),
            );
            ui.add_space(4.0);
            ui.label(
                egui::RichText::new("Nothing is permanently deleted immediately — mail can still be restored from Trash.")
                    .size(12.0)
                    .color(c.text_muted),
            );
            ui.add_space(12.0);
            ui.label(theme::semibold("Type the email address to confirm:", 12.5, c.text_secondary));
            ui.add_space(4.0);
            ui.add(
                egui::TextEdit::singleline(&mut confirm.typed)
                    .hint_text(confirm.account.as_str())
                    .margin(egui::Margin::symmetric(10, 7))
                    .desired_width(f32::INFINITY),
            );
            let matches = confirm.typed.trim().eq_ignore_ascii_case(confirm.account.trim());
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled_ui(matches, |ui| {
                        theme::button(ui, Some(Icon::Trash), "Delete all email", ButtonVariant::DangerSolid)
                    })
                    .inner
                    .clicked()
                {
                    decision = Some(true);
                }
                if theme::button(ui, None, "Cancel", ButtonVariant::Secondary).clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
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
            let c = Colors::of(ui);
            ui.set_max_width(400.0);
            ui.horizontal(|ui| {
                let (ic, _) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::hover());
                icons::paint(ui.painter(), ic, Icon::Ban, c.danger);
                ui.label(theme::semibold(format!("Block {sender}?"), 17.0, c.text_primary));
            });
            ui.add_space(8.0);
            if sender.contains('@') {
                ui.label(
                    egui::RichText::new("All existing mail from this sender will be moved to Trash across every signed-in account, and future mail on every refresh.")
                        .size(13.0)
                        .color(c.text_secondary),
                );
            } else {
                ui.label(
                    egui::RichText::new(format!(
                        "All existing mail from any address at {sender} (including subdomains) will be moved to Trash across every signed-in account, and future mail on every refresh."
                    ))
                    .size(13.0)
                    .color(c.text_secondary),
                );
                if filter::is_public_mail_domain(&sender) {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(c.danger_soft)
                        .stroke(egui::Stroke::new(1.0, c.danger_border))
                        .corner_radius(egui::CornerRadius::same(8))
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.colored_label(
                                c.danger,
                                format!("{sender} is a public email provider. Blocking it will trash mail from everyone who uses it, not only this sender."),
                            );
                        });
                }
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if theme::button(ui, Some(Icon::Ban), "Block & trash mail", ButtonVariant::DangerSolid).clicked() {
                    decision = Some(true);
                }
                if theme::button(ui, None, "Cancel", ButtonVariant::Secondary).clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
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
        let c = Colors::of(ui);
        let max_list_w = (ui.available_width() * 0.48).clamp(280.0, 560.0);
        egui::Panel::left("message_list")
            .resizable(true)
            .default_size(370.0)
            .size_range(260.0..=max_list_w)
            .frame(egui::Frame::new().fill(c.bg_sidebar))
            .show(ui, |ui| self.message_list(ui, today));
        let action = egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(c.bg_canvas))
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
            Some(PaneAction::CreateRuleFrom(sender)) => {
                self.rules_dialog.open = true;
                self.rules_dialog.adding = true;
                self.rules_dialog.editing = None;
                self.rules_dialog.draft = Rule {
                    name: String::new(),
                    enabled: true,
                    field: Field::Sender,
                    kind: MatchKind::Contains,
                    pattern: sender,
                    action: RuleAction::LowPriority,
                };
            }
            Some(PaneAction::CopyEmail(email)) => {
                ui.ctx().copy_text(email.clone());
                self.toast(format!("Copied {email}"));
            }
            Some(PaneAction::Summarize(k)) => self.summarize(k),
            Some(PaneAction::StopAi(job)) => self.stop_ai(job),
            Some(PaneAction::AiSettings) => self.open_ai_settings(),
            None => {}
        }
        let ctx = ui.ctx().clone();
        self.report_window(&ctx);
        self.ai_settings_window(&ctx);
        self.rules_window(&ctx);
        self.delete_window(&ctx);
        self.blocked_window(&ctx);
        self.block_confirm_window(&ctx);
        self.shortcuts_window(&ctx);
    }
}

enum RowAction {
    None,
    Select,
    QuickTrash,
}

/// Crafted 3-line message row: unread gutter dot, soft avatar, sender + date,
/// crisp subject, snippet + rule tag, and hover quick-trash / checkbox.
#[allow(clippy::too_many_arguments)]
fn message_row(
    ui: &mut egui::Ui,
    msg: &Message,
    verdict: &Verdict,
    rule_tag: Option<&str>,
    selected: bool,
    checked: &mut bool,
    any_checked: bool,
    show_account: bool,
    today: NaiveDate,
) -> RowAction {
    let c = Colors::of(ui);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), ROW_HEIGHT), egui::Sense::click());

    // Track pointer inside the row rect so hover buttons stay responsive.
    let pointer_in_row = ui.rect_contains_pointer(rect);
    let hovered = response.hovered() || pointer_in_row;
    let card = rect.shrink2(egui::vec2(7.0, 2.5));

    let fill = if selected {
        Some(c.accent_soft)
    } else if *checked {
        Some(c.accent_soft.gamma_multiply(0.65))
    } else if verdict.highlight {
        Some(c.warning_soft)
    } else if hovered {
        Some(c.bg_hover)
    } else {
        None
    };
    if let Some(fill) = fill {
        ui.painter().rect_filled(card, egui::CornerRadius::same(10), fill);
    }
    if selected {
        ui.painter().rect_stroke(
            card,
            egui::CornerRadius::same(10),
            egui::Stroke::new(1.0, c.accent_border),
            egui::StrokeKind::Inside,
        );
        let bar = egui::Rect::from_min_size(
            card.left_top() + egui::vec2(1.5, 9.0),
            egui::vec2(3.0, card.height() - 18.0),
        );
        ui.painter().rect_filled(bar, egui::CornerRadius::same(2), c.accent);
    } else if verdict.highlight {
        let bar = egui::Rect::from_min_size(
            card.left_top() + egui::vec2(1.5, 11.0),
            egui::vec2(2.5, card.height() - 22.0),
        );
        ui.painter().rect_filled(bar, egui::CornerRadius::same(2), c.warning);
    } else if !hovered && !*checked {
        // Subtle hairline divider indented past the avatar
        let y = rect.bottom() - 0.5;
        ui.painter().line_segment(
            [egui::pos2(card.left() + 56.0, y), egui::pos2(card.right() - 8.0, y)],
            egui::Stroke::new(1.0, c.border_subtle.gamma_multiply(0.55)),
        );
    }

    let dim = verdict.is_low_priority();
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(card.shrink2(egui::vec2(10.0, 8.0))));
    if dim && !selected {
        child.multiply_opacity(0.62);
    }

    let sender = msg.from.as_ref().map_or("(unknown sender)", |a| a.short());
    let mut action = RowAction::None;
    let mut check_clicked = false;

    child.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;

        // Left unread indicator dot in a 10px gutter
        let (dot_rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 36.0), egui::Sense::hover());
        if msg.unread {
            ui.painter().circle_filled(
                egui::pos2(dot_rect.left() + 3.0, dot_rect.center().y),
                3.2,
                c.accent,
            );
        }

        // Avatar (clean single avatar column; bulk checkbox lives cleanly on the right edge)
        let (avatar_rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
        theme::paint_avatar(ui.painter(), avatar_rect, sender, c.dark);

        ui.add_space(10.0);

        let show_controls = hovered || *checked || any_checked;
        let right_reserve = if hovered { 50.0 } else if show_controls { 26.0 } else { 0.0 };

        // 3-line text stack: Sender + Date | Subject | Snippet + Rule pill
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let text_w = (ui.available_width() - right_reserve).max(80.0);
            ui.set_max_width(text_w);

            // Line 1: Sender (left) & Timestamp + optional account (right)
            let date = msg.date.map(|d| short_date(d, today)).unwrap_or_default();
            let date_col = if msg.unread { c.accent } else { c.text_muted };
            let date_font = if msg.unread {
                theme::font_semibold(11.5)
            } else {
                theme::font_regular(11.5)
            };
            ui.allocate_ui_with_layout(
                egui::vec2(text_w, 18.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    ui.add(
                        egui::Label::new(egui::RichText::new(date).font(date_font).color(date_col))
                            .selectable(false),
                    );
                    if show_account {
                        let short_acc = msg.account.split('@').next().unwrap_or(&msg.account);
                        theme::badge_pill(ui, short_acc, c.accent_soft, c.accent);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let sender_rt = if msg.unread {
                            theme::semibold(sender, 13.5, c.text_primary)
                        } else {
                            egui::RichText::new(sender).font(theme::font_regular(13.5)).color(c.text_secondary)
                        };
                        ui.add(egui::Label::new(sender_rt).truncate().selectable(false));
                    });
                },
            );

            // Line 2: Subject
            let subject = if msg.subject.is_empty() { "(no subject)" } else { &msg.subject };
            let subj_rt = if msg.unread {
                theme::semibold(subject, 13.0, c.text_primary)
            } else {
                egui::RichText::new(subject).font(theme::font_regular(13.0)).color(c.text_primary.gamma_multiply(0.88))
            };
            ui.add(egui::Label::new(subj_rt).truncate().selectable(false));

            // Line 3: Snippet + optional compact rule tag
            ui.allocate_ui_with_layout(
                egui::vec2(text_w, 17.0),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if let Some(tag) = rule_tag {
                        let (bg, fg) = if verdict.highlight {
                            (c.warning_soft, c.warning)
                        } else {
                            (c.bg_elevated, c.text_muted)
                        };
                        theme::badge_pill(ui, tag, bg, fg);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let snip = if msg.snippet.is_empty() { " " } else { msg.snippet.as_str() };
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(snip).font(theme::font_regular(12.0)).color(c.text_muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });
                },
            );
        });

        // Right hover quick-actions (quick trash + custom checkbox)
        if show_controls {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let (cb_box, cb_resp) = ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
                theme::paint_checkbox(ui.painter(), cb_box.shrink(1.5), *checked, cb_resp.hovered(), c);
                if cb_resp.clicked() {
                    *checked = !*checked;
                    check_clicked = true;
                }
                cb_resp.on_hover_text("Select for bulk delete (x)");

                if hovered
                    && theme::icon_button_sized(ui, Icon::Trash, 22.0, 13.0, "Move to Trash", ButtonVariant::DangerGhost)
                        .clicked()
                {
                    action = RowAction::QuickTrash;
                }
            });
        }
    });

    if matches!(action, RowAction::None) && !check_clicked && response.clicked() {
        action = RowAction::Select;
    }
    action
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

/// Human-friendly relative timestamp for the reading pane header.
fn relative_time(d: DateTime<Local>) -> String {
    let secs = (Local::now() - d).num_seconds();
    if secs < 60 {
        "Just now".into()
    } else if secs < 3600 {
        format!("{} min ago", secs / 60)
    } else if secs < 86_400 {
        let h = secs / 3600;
        format!("{h} hr{} ago", if h == 1 { "" } else { "s" })
    } else if secs < 7 * 86_400 {
        let days = secs / 86_400;
        format!("{days} day{} ago", if days == 1 { "" } else { "s" })
    } else {
        let weeks = secs / (7 * 86_400);
        if weeks < 8 {
            format!("{weeks} wk{} ago", if weeks == 1 { "" } else { "s" })
        } else {
            d.format("%b %Y").to_string()
        }
    }
}

/// A summary or report as it streams in. True if "Ollama settings…" was clicked.
fn ai_text_ui(ui: &mut egui::Ui, t: &AiText) -> bool {
    let c = Colors::of(ui);
    if !t.tidied.is_empty() {
        rich_ui::render_ai_text(ui, &t.tidied);
    }
    match &t.state {
        AiState::Waiting => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new("Waiting for Ollama… The first request may take a moment while the model loads.")
                        .size(12.5)
                        .color(c.text_muted),
                );
            });
        }
        AiState::Writing => {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(egui::RichText::new("Writing…").size(12.0).color(c.ai));
            });
        }
        AiState::Done => {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(format!("Generated locally by {} · Verify details before acting.", t.model))
                    .size(11.5)
                    .color(c.text_muted),
            );
        }
        AiState::Stopped => {
            ui.add_space(4.0);
            ui.label(egui::RichText::new("Generation stopped.").size(12.0).color(c.text_muted));
        }
        AiState::Failed(e) => {
            ui.colored_label(c.danger, e);
            ui.add_space(4.0);
            return theme::button(ui, Some(Icon::Settings), "Ollama settings…", ButtonVariant::Secondary).clicked();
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

        let c = Colors::of(ui);
        egui::Panel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(c.bg_surface)
                    .inner_margin(egui::Margin::symmetric(14, 9)),
            )
            .show(ui, |ui| {
                self.top_bar(ui);
            });
        if matches!(self.auth, AuthState::SignedIn { .. }) && !self.adding_account {
            self.inbox_ui(ui);
        } else {
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(c.bg_canvas))
                .show(ui, |ui| {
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
