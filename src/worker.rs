//! Background worker with persistent IMAP connection pooling and per-account parallelism.
//!
//! The UI sends [`Command`]s and receives [`Event`]s over channels, so the UI
//! thread never blocks on I/O.
//!
//! Key performance properties:
//! - Startup [`Command::Restore`] loads stored accounts locally and announces
//!   them immediately without blocking on IMAP logins.
//! - Each signed-in account keeps a warm pooled [`MailClient`] connection
//!   (reconnecting transparently on idle timeout or network drop), eliminating
//!   TCP + TLS + IMAP login + folder `LIST` overhead on every action.
//! - Multi-account operations (`SyncAll`, `TrashBlocked`, `TrashBlockedSender`)
//!   run in parallel across accounts.
//! - Inbox sync runs *before* blocked-sender cleanup so new mail renders right away.
//! - Message bodies are fetched lazily on demand (high priority) and hydrated
//!   in small background batches (low priority, yielding immediately to user actions).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::auth::{self, Account, AuthError, CredentialStore, Provider};
use crate::cache;
use crate::filter::{self, Search};
use crate::mail::{ApiError, InboxSync, Login, MailClient};
use crate::model::{BodyPartHint, BodyText, Message};
use crate::oauth;

/// Reconnect pooled IMAP sessions that have sat idle longer than this (well
/// below Gmail's ~29 min and Outlook's ~10 min server idle timeouts).
const MAX_CONN_IDLE: Duration = Duration::from_secs(240);

/// How many message bodies are fetched in one low-priority background batch.
const PREFETCH_BATCH: usize = 8;

/// Unique ID per tracked worker command, used to match [`Event::Done`] to sweeps.
pub type CmdId = u64;

/// A body-fetch request item: `(uid, bodystructure hint, rfc822 size)`.
pub type BodyTarget = (u32, Option<BodyPartHint>, u32);

pub enum Command {
    /// Load the stored accounts from keychain/file and announce them immediately.
    Restore { prefer: Option<String> },
    /// Verify and add a Gmail account. It becomes the active one.
    SignIn(Account),
    /// Sign in to a Microsoft account in the browser (device code flow) with
    /// this app registration, then add it. Send via [`WorkerHandle::sign_in_microsoft`].
    SignInMicrosoft { client_id: String },
    /// Remove one account (by address) from this device.
    SignOut(String),
    /// Choose the account whose INBOX is shown and acted on.
    Activate(String),
    /// Bring the active INBOX up to date, then optionally trash blocked-sender
    /// mail in every account in the background.
    Sync {
        known: Vec<u32>,
        uid_validity: Option<u32>,
        page: u32,
        blocked: Vec<String>,
        run_blocked: bool,
    },
    /// Bring every account's INBOX up to date in parallel, then optionally trash
    /// blocked-sender mail in every account.
    SyncAll {
        known: Vec<(String, Vec<u32>, Option<u32>)>,
        page: u32,
        blocked: Vec<String>,
        run_blocked: bool,
    },
    /// Load up to `page` messages older than UID `oldest` in the active account.
    LoadOlder { oldest: u32, page: u32 },
    /// Count messages in `account` matching a search (for the delete preview).
    Search { account: String, search: Search },
    /// Move every message in `account` matching a search to Trash.
    TrashMatching { account: String, search: Search },
    /// Move specific INBOX messages of `account` to Trash.
    TrashMessages { account: String, uids: Vec<u32> },
    /// Trash blocked-sender mail in every account now, and report the count even if zero.
    TrashBlocked { blocked: Vec<String> },
    /// Trash mail from a single newly blocked sender across every account in parallel.
    TrashBlockedSender { sender: String },
    /// Move every message in `account` to Trash. The UI asks for confirmation first.
    TrashEverything { account: String },
    /// Immediately fetch the readable body of specific message(s) (high priority,
    /// e.g. the user clicked an email). Does not emit [`Event::Done`].
    FetchBodyNow { account: String, targets: Vec<BodyTarget> },
    /// Queue low-priority background body hydration for an account's messages.
    /// Replaces any pending prefetch queue for other accounts. Does not emit [`Event::Done`].
    PrefetchBodies { account: String, targets: Vec<BodyTarget> },
}

/// A signed-in account, as the UI sees it (no secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    pub email: String,
    pub provider: Provider,
    /// Outlook only: the Microsoft client ID it signed in with (not a secret).
    /// Pre-fills the sign-in form when adding another Outlook account.
    pub client_id: String,
}

pub enum Event {
    /// The signed-in accounts, which one is active, and where they're stored.
    SignedIn { accounts: Vec<AccountInfo>, active: String, store: CredentialStore },
    /// No accounts are signed in.
    SignedOut,
    /// Microsoft sign-in is waiting for the user to enter `user_code` at `verification_uri`.
    DeviceCode { user_code: String, verification_uri: String },
    /// Adding an account failed. The sign-in form stays open.
    SignInFailed { message: String, details: String },
    /// The user cancelled Microsoft sign-in.
    SignInCancelled,
    /// `account` says which INBOX the result belongs to, so a late result for a
    /// previously shown account can be ignored.
    Synced { account: String, sync: InboxSync },
    /// One account's part of a [`Command::SyncAll`].
    SyncedAll { account: String, sync: InboxSync },
    Older { account: String, messages: Vec<Message>, total: usize },
    /// Readable bodies fetched lazily (either on demand or via background prefetch).
    BodiesLoaded { account: String, bodies: Vec<(u32, BodyText)> },
    SearchResult { search: Search, count: usize, sample: Vec<Message> },
    /// Messages were moved to Trash. `uids` are INBOX UIDs, when known.
    /// `resync` asks the UI to refresh the INBOX afterwards.
    Trashed { count: usize, uids: Vec<u32>, what: String, resync: bool },
    /// How far a sweeping job has got: `fraction` from 0 to 1, and a line of status text.
    Progress { id: CmdId, fraction: f32, text: String },
    /// A tracked foreground command finished (success or error).
    Done { id: CmdId },
    /// An error to show to the user. `signed_out` is set when no account is left.
    /// `details` is the full technical text, shown only when the user asks.
    Error { message: String, details: Option<String>, signed_out: bool },
}

pub struct WorkerHandle {
    state: Arc<WorkerState>,
    prefetch: Arc<PrefetchQueue>,
    pub rx: Receiver<Event>,
    next_id: AtomicU64,
}

impl WorkerHandle {
    /// Send a tracked foreground command and return its [`CmdId`].
    pub fn send(&self, cmd: Command) -> CmdId {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        self.dispatch(id, cmd);
        id
    }

    /// Send an untracked fire-and-forget command (e.g. `Activate`, `FetchBodyNow`, `PrefetchBodies`).
    pub fn send_untracked(&self, cmd: Command) {
        self.dispatch(0, cmd);
    }

    pub fn sign_in_microsoft(&self, client_id: String) {
        self.state.cancel.store(false, Ordering::Relaxed);
        self.send_untracked(Command::SignInMicrosoft { client_id });
    }

    pub fn cancel_sign_in(&self) {
        self.state.cancel.store(true, Ordering::Relaxed);
    }

    fn dispatch(&self, id: CmdId, cmd: Command) {
        match cmd {
            Command::Activate(email) => {
                let mut accs = self.state.accounts.lock().unwrap();
                if accs.accounts.iter().any(|a| a.email == email) {
                    accs.active = Some(email);
                }
            }
            Command::PrefetchBodies { account, targets } => {
                self.prefetch.enqueue(account, targets);
            }
            Command::FetchBodyNow { account, targets } => {
                let state = self.state.clone();
                state.urgent_waiting.fetch_add(1, Ordering::SeqCst);
                std::thread::Builder::new()
                    .name("gatekeep-body".into())
                    .spawn(move || {
                        let _guard = UrgentGuard(&state.urgent_waiting);
                        if let Some(bodies) = state.with_account(&account, |c| c.fetch_bodies(&targets)) {
                            state.emit(Event::BodiesLoaded { account, bodies });
                        }
                    })
                    .expect("spawn body fetch thread");
            }
            other => {
                let state = self.state.clone();
                let tracked = id != 0;
                let is_urgent = matches!(
                    other,
                    Command::TrashMessages { .. }
                        | Command::Search { .. }
                        | Command::LoadOlder { .. }
                        | Command::TrashMatching { .. }
                );
                if is_urgent {
                    state.urgent_waiting.fetch_add(1, Ordering::SeqCst);
                }
                std::thread::Builder::new()
                    .name("gatekeep-cmd".into())
                    .spawn(move || {
                        let _guard = is_urgent.then_some(UrgentGuard(&state.urgent_waiting));
                        state.handle(id, other);
                        if tracked {
                            state.emit(Event::Done { id });
                        }
                    })
                    .expect("spawn command thread");
            }
        }
    }
}

struct UrgentGuard<'a>(&'a AtomicUsize);
impl Drop for UrgentGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub fn spawn(ctx: eframe::egui::Context) -> WorkerHandle {
    let (evt_tx, evt_rx) = channel::<Event>();
    let state = Arc::new(WorkerState {
        accounts: Mutex::new(AccountsState {
            accounts: Vec::new(),
            active: None,
            store: CredentialStore::Keychain,
        }),
        tokens: Mutex::new(HashMap::new()),
        conns: Mutex::new(HashMap::new()),
        cancel: Arc::new(AtomicBool::new(false)),
        urgent_waiting: Arc::new(AtomicUsize::new(0)),
        tx: evt_tx,
        ctx,
    });
    let prefetch = Arc::new(PrefetchQueue::new());
    spawn_prefetch_thread(state.clone(), prefetch.clone());
    WorkerHandle {
        state,
        prefetch,
        rx: evt_rx,
        next_id: AtomicU64::new(0),
    }
}

/// Low-priority background body-hydration queue. Yields immediately whenever
/// an urgent interactive command (open email, delete, search) is waiting.
struct PrefetchQueue {
    inner: Mutex<PrefetchInner>,
    wake: Condvar,
}

struct PrefetchInner {
    items: VecDeque<(String, BodyTarget)>,
}

impl PrefetchQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(PrefetchInner { items: VecDeque::new() }),
            wake: Condvar::new(),
        }
    }

    fn enqueue(&self, account: String, targets: Vec<BodyTarget>) {
        if targets.is_empty() {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        // Keep items for the same account that aren't duplicates; prioritize newly
        // enqueued items (newest view) at the front.
        guard.items.retain(|(a, (u, _, _))| !(a == &account && targets.iter().any(|(nu, _, _)| nu == u)));
        for t in targets.into_iter().rev() {
            guard.items.push_front((account.clone(), t));
        }
        // Cap queue size so rapid switching never builds an unbounded backlog.
        while guard.items.len() > 250 {
            guard.items.pop_back();
        }
        self.wake.notify_one();
    }

    fn pop_batch(&self) -> Option<(String, Vec<BodyTarget>)> {
        let mut guard = self.inner.lock().unwrap();
        while guard.items.is_empty() {
            guard = self.wake.wait(guard).unwrap();
        }
        let (account, first) = guard.items.pop_front()?;
        let mut batch = Vec::with_capacity(PREFETCH_BATCH);
        batch.push(first);
        while batch.len() < PREFETCH_BATCH {
            if guard.items.front().is_some_and(|(a, _)| a == &account) {
                if let Some((_, t)) = guard.items.pop_front() {
                    batch.push(t);
                }
            } else {
                break;
            }
        }
        Some((account, batch))
    }
}

fn spawn_prefetch_thread(state: Arc<WorkerState>, queue: Arc<PrefetchQueue>) {
    std::thread::Builder::new()
        .name("gatekeep-prefetch".into())
        .spawn(move || {
            while let Some((account, batch)) = queue.pop_batch() {
                // Yield briefly if the user has an urgent command waiting on a connection.
                while state.urgent_waiting.load(Ordering::SeqCst) > 0 {
                    std::thread::sleep(Duration::from_millis(25));
                }
                // Skip silently if the account was signed out in the meantime.
                if !state.has_account(&account) {
                    continue;
                }
                // Don't surface transient errors from speculative background prefetch.
                if let Some(bodies) = state.with_account_quiet(&account, |c| c.fetch_bodies(&batch))
                    && !bodies.is_empty()
                {
                    state.emit(Event::BodiesLoaded { account, bodies });
                }
            }
        })
        .expect("spawn prefetch thread");
}

struct AccountsState {
    accounts: Vec<Account>,
    active: Option<String>,
    store: CredentialStore,
}

/// Pooled IMAP connection for a single account.
#[derive(Default)]
struct AccountConn {
    client: Option<(MailClient, Instant)>,
}

struct WorkerState {
    accounts: Mutex<AccountsState>,
    /// Outlook access tokens (in memory only), keyed by lowercase address.
    tokens: Mutex<HashMap<String, (String, Instant)>>,
    /// Per-account persistent IMAP connections, keyed by lowercase address.
    conns: Mutex<HashMap<String, Arc<Mutex<AccountConn>>>>,
    cancel: Arc<AtomicBool>,
    urgent_waiting: Arc<AtomicUsize>,
    tx: Sender<Event>,
    ctx: eframe::egui::Context,
}

impl WorkerState {
    fn emit(&self, e: Event) {
        let _ = self.tx.send(e);
        self.ctx.request_repaint();
    }

    fn error(&self, err: ApiError, signed_out: bool) {
        log::warn!("worker error: {}", err.kind());
        self.emit(Event::Error {
            message: err.to_string(),
            details: Some(err.details()),
            signed_out,
        });
    }

    fn has_account(&self, email: &str) -> bool {
        self.accounts
            .lock()
            .unwrap()
            .accounts
            .iter()
            .any(|a| a.email == email)
    }

    fn get_account(&self, email: &str) -> Option<Account> {
        self.accounts
            .lock()
            .unwrap()
            .accounts
            .iter()
            .find(|a| a.email == email)
            .cloned()
    }

    fn active_email(&self) -> Option<String> {
        self.accounts.lock().unwrap().active.clone()
    }

    fn emails(&self) -> Vec<String> {
        self.accounts
            .lock()
            .unwrap()
            .accounts
            .iter()
            .map(|a| a.email.clone())
            .collect()
    }

    fn conn_slot(&self, email: &str) -> Arc<Mutex<AccountConn>> {
        let key = email.to_lowercase();
        let mut map = self.conns.lock().unwrap();
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(AccountConn::default())))
            .clone()
    }

    fn store_warm_client(&self, email: &str, client: MailClient) {
        let slot = self.conn_slot(email);
        let mut guard = slot.lock().unwrap();
        if let Some((old, _)) = guard.client.replace((client, Instant::now())) {
            old.logout();
        }
    }

    fn drop_connection(&self, email: &str) {
        let key = email.to_lowercase();
        let slot = self.conns.lock().unwrap().remove(&key);
        if let Some(slot) = slot
            && let Some((client, _)) = slot.lock().unwrap().client.take()
        {
            client.logout();
        }
    }

    /// Tell the UI which accounts are signed in, or that none are.
    fn announce(&self) {
        let mut accs = self.accounts.lock().unwrap();
        if accs.accounts.is_empty() {
            accs.active = None;
            drop(accs);
            self.emit(Event::SignedOut);
            return;
        }
        let active_is_valid = accs
            .active
            .as_ref()
            .is_some_and(|a| accs.accounts.iter().any(|acc| &acc.email == a));
        if !active_is_valid {
            accs.active = Some(accs.accounts[0].email.clone());
        }
        let active = accs.active.clone().unwrap_or_default();
        let store = accs.store;
        let accounts = accs
            .accounts
            .iter()
            .map(|a| AccountInfo {
                email: a.email.clone(),
                provider: a.provider,
                client_id: a.client_id.clone(),
            })
            .collect();
        drop(accs);
        self.emit(Event::SignedIn { accounts, active, store });
    }

    /// Write the account list to the keychain (or the fallback file).
    fn save_accounts_locked(accs: &mut AccountsState) -> Result<(), AuthError> {
        if accs.accounts.is_empty() {
            return auth::delete_all_accounts();
        }
        accs.store = auth::save_accounts(&accs.accounts)?;
        Ok(())
    }

    /// Remove one account from this device. Used for sign-out and revoked credentials.
    fn forget(&self, email: &str) {
        self.drop_connection(email);
        self.tokens.lock().unwrap().remove(&email.to_lowercase());
        cache::remove_account(email);
        let saved = {
            let mut accs = self.accounts.lock().unwrap();
            accs.accounts.retain(|a| !a.email.eq_ignore_ascii_case(email));
            if accs
                .active
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(email))
            {
                accs.active = None;
            }
            Self::save_accounts_locked(&mut accs)
        };
        // Announce first: the UI clears errors when it hears about a sign-in.
        self.announce();
        if let Err(e) = saved {
            self.error(e.into(), false);
        }
    }

    /// Add (or replace) a verified account and make it the active one.
    fn add_account(&self, account: Account, warm_client: MailClient) {
        let email = account.email.clone();
        self.store_warm_client(&email, warm_client);
        let saved = {
            let mut accs = self.accounts.lock().unwrap();
            accs.accounts.retain(|a| !a.email.eq_ignore_ascii_case(&email));
            accs.accounts.push(account);
            accs.active = Some(email);
            Self::save_accounts_locked(&mut accs)
        };
        self.announce();
        if let Err(e) = saved {
            self.error(e.into(), false);
        }
    }

    fn sign_in_failed(&self, e: ApiError) {
        if matches!(e, ApiError::Auth(AuthError::Cancelled)) {
            self.emit(Event::SignInCancelled);
            return;
        }
        log::warn!("sign-in failed: {}", e.kind());
        self.emit(Event::SignInFailed {
            message: e.to_string(),
            details: e.details(),
        });
    }

    fn handle(&self, id: CmdId, cmd: Command) {
        match cmd {
            Command::Restore { prefer } => match auth::load_accounts() {
                Some((accounts, store)) => {
                    // Announce immediately without blocking startup on IMAP handshakes!
                    // Any revoked credentials are caught and forgotten on the first real sync.
                    let mut accs = self.accounts.lock().unwrap();
                    accs.accounts = accounts;
                    accs.store = store;
                    accs.active = prefer.filter(|p| accs.accounts.iter().any(|a| &a.email == p));
                    drop(accs);
                    self.announce();
                }
                None => self.announce(),
            },
            Command::SignIn(account) => {
                let login = Login::Password(&account.app_password);
                match connect_and_verify(&account.email, account.provider, login) {
                    Ok(client) => self.add_account(account, client),
                    Err(e) => self.sign_in_failed(e),
                }
            }
            Command::SignInMicrosoft { client_id } => match self.microsoft_sign_in(&client_id) {
                Ok((account, client)) => self.add_account(account, client),
                Err(e) => self.sign_in_failed(e),
            },
            Command::SignOut(email) => self.forget(&email),
            Command::Activate(_) | Command::FetchBodyNow { .. } | Command::PrefetchBodies { .. } => {}
            Command::Sync {
                known,
                uid_validity,
                page,
                blocked,
                run_blocked,
            } => {
                let Some(active) = self.active_email() else {
                    self.announce();
                    return;
                };
                // Sync INBOX first so new mail renders immediately, before any blocked sweep.
                if let Some(mut sync) = self.with_account(&active, |c| {
                    let mut s = c.sync_inbox(&known, uid_validity, page)?;
                    trash_blocked_from_new(c, &mut s, &blocked);
                    Ok(s)
                }) {
                    tag(&mut sync.new, &active);
                    self.emit(Event::Synced { account: active, sync });
                }
                if run_blocked {
                    self.trash_blocked_quietly(&blocked);
                }
            }
            Command::SyncAll {
                known,
                page,
                blocked,
                run_blocked,
            } => {
                let emails = self.emails();
                // Sync every account's INBOX in parallel!
                std::thread::scope(|s| {
                    for email in &emails {
                        let known_entry = known.iter().find(|(a, _, _)| a == email);
                        let known_uids = known_entry.map_or(&[][..], |(_, k, _)| k.as_slice());
                        let uid_validity = known_entry.and_then(|(_, _, v)| *v);
                        let blocked = &blocked;
                        s.spawn(move || {
                            if let Some(mut sync) = self.with_account(email, |c| {
                                let mut res = c.sync_inbox(known_uids, uid_validity, page)?;
                                trash_blocked_from_new(c, &mut res, blocked);
                                Ok(res)
                            }) {
                                tag(&mut sync.new, email);
                                self.emit(Event::SyncedAll {
                                    account: email.clone(),
                                    sync,
                                });
                            }
                        });
                    }
                });
                if run_blocked {
                    self.trash_blocked_quietly(&blocked);
                }
            }
            Command::LoadOlder { oldest, page } => {
                if let Some(account) = self.active_email()
                    && let Some((mut messages, total)) =
                        self.with_account(&account, |c| c.fetch_older(oldest, page))
                {
                    tag(&mut messages, &account);
                    self.emit(Event::Older { account, messages, total });
                }
            }
            Command::Search { account, search } => {
                if let Some((count, sample)) = self.with_account(&account, |c| c.search_all_mail(&search, 5)) {
                    self.emit(Event::SearchResult { search, count, sample });
                }
            }
            Command::TrashMatching { account, search } => {
                if let Some(count) = self.with_account(&account, |c| c.trash_matching(&search)) {
                    log::info!("trashed {count} messages matching a search");
                    self.emit(Event::Trashed {
                        count,
                        uids: Vec::new(),
                        what: "matching the filter".into(),
                        resync: true,
                    });
                }
            }
            Command::TrashBlocked { blocked } => {
                if let Some(count) = self.trash_blocked(id, &blocked, true) {
                    self.emit(Event::Trashed {
                        count,
                        uids: Vec::new(),
                        what: "from blocked senders".into(),
                        resync: true,
                    });
                }
            }
            Command::TrashBlockedSender { sender } => {
                if let Some(count) = self.trash_blocked(id, std::slice::from_ref(&sender), false) {
                    if count > 0 {
                        self.emit(Event::Trashed {
                            count,
                            uids: Vec::new(),
                            what: format!("from {sender}"),
                            resync: true,
                        });
                    }
                }
            }
            Command::TrashEverything { account } => {
                let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
                let mut progress = |fraction: f32, moved: usize| {
                    let s = if moved == 1 { "" } else { "s" };
                    let text = format!("{moved} email{s} moved to Trash so far");
                    let _ = tx.send(Event::Progress { id, fraction, text });
                    ctx.request_repaint();
                };
                if let Some(count) =
                    self.with_account(&account, |c| c.trash_everything_with_progress(&mut progress))
                {
                    log::info!("trashed all {count} messages in the account");
                    self.emit(Event::Trashed {
                        count,
                        uids: Vec::new(),
                        what: format!("from {account}"),
                        resync: true,
                    });
                }
            }
            Command::TrashMessages { account, uids } => {
                if let Some(count) = self.with_account(&account, |c| c.trash_inbox_uids(&uids)) {
                    self.emit(Event::Trashed {
                        count,
                        uids,
                        what: String::new(),
                        resync: false,
                    });
                }
            }
        }
    }

    /// [`Self::trash_blocked`] after a sync: no progress modal, and a notice only if something moved.
    fn trash_blocked_quietly(&self, blocked: &[String]) {
        if let Some(trashed) = self.trash_blocked(0, blocked, false)
            && trashed > 0
        {
            self.emit(Event::Trashed {
                count: trashed,
                uids: Vec::new(),
                what: "from blocked senders".into(),
                resync: true,
            });
        }
    }

    /// Trash mail from blocked senders in every signed-in account in parallel.
    /// `None` if the block list is empty (an empty filter must never run).
    fn trash_blocked(&self, id: CmdId, blocked: &[String], report: bool) -> Option<usize> {
        let search = filter::blocked_search(blocked)?;
        let emails = self.emails();
        let n = emails.len().max(1);
        let progress_state = Mutex::new((vec![0.0f32; n], vec![0usize; n]));
        let trashed = AtomicUsize::new(0);

        std::thread::scope(|s| {
            for (i, email) in emails.iter().enumerate() {
                let search = &search;
                let progress_state = &progress_state;
                let trashed = &trashed;
                s.spawn(move || {
                    let mut on_progress = |f: f32, moved: usize| {
                        if report {
                            let (total_frac, total_moved) = {
                                let mut guard = progress_state.lock().unwrap();
                                guard.0[i] = f.clamp(0.0, 1.0);
                                guard.1[i] = moved;
                                let avg = guard.0.iter().sum::<f32>() / n as f32;
                                let sum = guard.1.iter().sum::<usize>();
                                (avg, sum)
                            };
                            let text = format!(
                                "Checking {} account{} · {total_moved} moved to Trash",
                                n,
                                if n == 1 { "" } else { "s" }
                            );
                            self.emit(Event::Progress {
                                id,
                                fraction: total_frac,
                                text,
                            });
                        }
                    };
                    on_progress(0.0, 0);
                    let moved = self
                        .with_account(email, |c| c.trash_matching_with_progress(search, &mut on_progress))
                        .unwrap_or(0);
                    on_progress(1.0, moved);
                    trashed.fetch_add(moved, Ordering::Relaxed);
                });
            }
        });

        let total = trashed.load(Ordering::Relaxed);
        if total > 0 {
            log::info!("trashed {total} messages from blocked senders");
        }
        Some(total)
    }

    /// Run the device code flow, then confirm the account can use IMAP and keep
    /// the warm connection open.
    fn microsoft_sign_in(&self, client_id: &str) -> Result<(Account, MailClient), ApiError> {
        let code = oauth::start_device_flow(client_id)?;
        self.emit(Event::DeviceCode {
            user_code: code.user_code.clone(),
            verification_uri: code.verification_uri.clone(),
        });
        let tokens = oauth::wait_for_tokens(client_id, &code, &self.cancel)?;
        let email = tokens.email.clone().ok_or_else(|| {
            AuthError::OAuth("Microsoft didn't say which address you signed in with.".into())
        })?;
        let refresh_token = tokens
            .refresh_token
            .clone()
            .ok_or_else(|| AuthError::OAuth("Microsoft didn't return a refresh token.".into()))?;
        let client = connect_and_verify(&email, Provider::Outlook, Login::Token(&tokens.access_token))?;
        self.tokens
            .lock()
            .unwrap()
            .insert(email.to_lowercase(), (tokens.access_token, tokens.expires_at));
        Ok((Account::outlook(&email, client_id, &refresh_token), client))
    }

    /// A valid Outlook access token for `account`: cached, or refreshed (in
    /// which case a rotated refresh token is saved).
    fn access_token(&self, account: &Account, allow_cached: bool) -> Result<String, ApiError> {
        let key = account.email.to_lowercase();
        if allow_cached {
            let guard = self.tokens.lock().unwrap();
            if let Some((token, expires)) = guard.get(&key)
                && Instant::now() < *expires
            {
                return Ok(token.clone());
            }
        }
        let tokens = oauth::refresh(&account.client_id, &account.refresh_token)?;
        if let Some(new) = tokens.refresh_token.filter(|r| *r != account.refresh_token) {
            let mut accs = self.accounts.lock().unwrap();
            if let Some(stored) = accs.accounts.iter_mut().find(|a| a.email == account.email) {
                stored.refresh_token = new;
                if let Err(e) = Self::save_accounts_locked(&mut accs) {
                    log::warn!("could not save refreshed Microsoft token ({})", e.kind());
                }
            }
        }
        self.tokens
            .lock()
            .unwrap()
            .insert(key, (tokens.access_token.clone(), tokens.expires_at));
        Ok(tokens.access_token)
    }

    /// Open a fresh IMAP connection for one account.
    fn connect(&self, account: &Account) -> Result<MailClient, ApiError> {
        match account.provider {
            Provider::Gmail => {
                MailClient::connect(&account.email, account.provider, Login::Password(&account.app_password))
            }
            Provider::Outlook => {
                let had_cached = self.tokens.lock().unwrap().contains_key(&account.email.to_lowercase());
                let token = self.access_token(account, true)?;
                match MailClient::connect(&account.email, account.provider, Login::Token(&token)) {
                    // A cached token may have been invalidated early; retry once with a fresh one.
                    Err(ApiError::Auth(AuthError::ImapRefused)) if had_cached => {
                        let token = self.access_token(account, false)?;
                        MailClient::connect(&account.email, account.provider, Login::Token(&token))
                    }
                    other => other,
                }
            }
        }
    }

    /// Run `f` on `email`'s pooled IMAP connection, reconnecting transparently
    /// once if a previously idle connection has been closed by the server.
    fn run_pooled<T>(
        &self,
        account: &Account,
        mut f: impl FnMut(&mut MailClient) -> Result<T, ApiError>,
    ) -> Result<T, ApiError> {
        let slot = self.conn_slot(&account.email);
        let mut guard = slot.lock().unwrap();

        // Discard connections that have been idle longer than MAX_CONN_IDLE.
        if let Some((_, last_used)) = &guard.client
            && last_used.elapsed() > MAX_CONN_IDLE
            && let Some((old, _)) = guard.client.take()
        {
            old.logout();
        }

        // Fast path: reuse an already-authenticated connection.
        if let Some((ref mut client, ref mut last_used)) = guard.client {
            match f(client) {
                Ok(v) => {
                    *last_used = Instant::now();
                    return Ok(v);
                }
                Err(e) if e.is_connection_error() => {
                    // Connection went stale; drop it and reconnect once below.
                    log::debug!("pooled connection dropped ({e}); reconnecting");
                    guard.client = None;
                }
                Err(e) => return Err(e),
            }
        }

        // Open a fresh connection, run `f`, and keep it pooled if healthy.
        let mut client = self.connect(account)?;
        let out = f(&mut client);
        match out {
            Ok(v) => {
                guard.client = Some((client, Instant::now()));
                Ok(v)
            }
            Err(e) => {
                if !e.is_connection_error() {
                    // Protocol-level error on an otherwise healthy connection: keep it pooled.
                    guard.client = Some((client, Instant::now()));
                }
                Err(e)
            }
        }
    }

    /// Run `f` on `email`'s pooled connection. Errors are reported to the UI;
    /// rejected credentials forget that account.
    fn with_account<T>(
        &self,
        email: &str,
        f: impl FnMut(&mut MailClient) -> Result<T, ApiError>,
    ) -> Option<T> {
        let account = self.get_account(email)?;
        match self.run_pooled(&account, f) {
            Ok(v) => Some(v),
            Err(e @ ApiError::Auth(AuthError::Rejected(_))) => {
                self.forget(&account.email);
                let signed_out = self.accounts.lock().unwrap().accounts.is_empty();
                self.error(e, signed_out);
                None
            }
            Err(e) => {
                self.error(e, false);
                None
            }
        }
    }

    /// Quiet variant used for speculative background prefetch (doesn't toast transient errors).
    fn with_account_quiet<T>(
        &self,
        email: &str,
        f: impl FnMut(&mut MailClient) -> Result<T, ApiError>,
    ) -> Option<T> {
        let account = self.get_account(email)?;
        match self.run_pooled(&account, f) {
            Ok(v) => Some(v),
            Err(e) => {
                log::debug!("background prefetch skipped ({}): {e}", account.email);
                None
            }
        }
    }
}

/// Immediately trash any newly fetched INBOX messages from blocked senders on
/// the already-open connection and remove them from `sync.new` so blocked mail
/// never flickers into the inbox list.
fn trash_blocked_from_new(client: &mut MailClient, sync: &mut InboxSync, blocked: &[String]) {
    if blocked.is_empty() || sync.new.is_empty() {
        return;
    }
    let matcher = filter::BlockedMatcher::new(blocked);
    let mut blocked_uids = Vec::new();
    for m in &sync.new {
        if let Some(from) = &m.from
            && matcher.is_blocked(&from.email)
        {
            blocked_uids.push(m.uid);
        }
    }
    if blocked_uids.is_empty() {
        return;
    }
    if client.trash_inbox_uids(&blocked_uids).is_ok() {
        sync.new.retain(|m| !blocked_uids.contains(&m.uid));
        sync.total = sync.total.saturating_sub(blocked_uids.len());
    }
}

/// Mark fetched messages as belonging to `account`.
fn tag(messages: &mut [Message], account: &str) {
    for m in messages {
        m.account = account.to_owned();
    }
}

/// Log in and open INBOX read-only to confirm the account works, returning the
/// warm connection so it can be pooled right away.
fn connect_and_verify(email: &str, provider: Provider, login: Login<'_>) -> Result<MailClient, ApiError> {
    let mut client = MailClient::connect(email, provider, login)?;
    let count = client.inbox_count()?;
    log::info!("signed in; INBOX has {count} messages");
    Ok(client)
}
