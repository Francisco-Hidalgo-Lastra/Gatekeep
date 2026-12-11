//! Mailbox access over IMAP, for Gmail and Outlook.
//!
//! Reading always uses `EXAMINE` (read-only) and `BODY.PEEK`, so browsing never
//! marks mail as read. The only write operation is moving messages to the
//! provider's Trash (Gmail) or Deleted Items (Outlook), which needs `SELECT`
//! and happens only in the `trash_*` methods.
//!
//! Gmail searches run server-side with Gmail's own syntax in All Mail. Outlook
//! has no All Mail and no Gmail syntax, so it searches each folder with
//! standard IMAP criteria and re-checks every match locally before acting on it.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Local, TimeZone};
use imap_proto::types::{BodyContentCommon, BodyContentSinglePart, BodyStructure, ContentEncoding, SectionPath};
use imap_proto::NameAttribute;
use mail_parser::{MessageParser, PartKind};

use crate::auth::{AuthError, Provider};
use crate::filter::Search;
use crate::body;
use crate::model::{Address, BodyPartHint, BodyText, Message};

const IMAP_PORT: u16 = 993;
/// Messages (or individual text parts) larger than this are skipped so we don't
/// download megabytes of raw attachments or giant newsletters.
pub const MAX_BODY_BYTES: u32 = 1024 * 1024;
const SNIPPET_LEN: usize = 200;
/// How many messages go in one IMAP MOVE command when trashing.
const MOVE_BATCH: usize = 200;
/// How many messages' headers are fetched at once when re-checking search results.
const HEADER_BATCH: usize = 100;

/// Minimal fetch query for listing INBOX messages: only the headers shown in
/// the UI plus `BODYSTRUCTURE` so bodies can be fetched lazily without
/// downloading attachments.
const LIST_FETCH_QUERY: &str =
    "(UID FLAGS RFC822.SIZE BODYSTRUCTURE BODY.PEEK[HEADER.FIELDS (FROM TO CC SUBJECT DATE MESSAGE-ID)])";

/// Minimal fetch query for search previews and Outlook search verification.
const PREVIEW_HEADER_QUERY: &str = "(UID FLAGS BODY.PEEK[HEADER.FIELDS (FROM SUBJECT DATE)])";
const FROM_ONLY_HEADER_QUERY: &str = "(UID FLAGS BODY.PEEK[HEADER.FIELDS (FROM)])";

type ImapSession = imap::Session<imap::Connection>;

#[derive(Debug, Clone)]
pub enum ApiError {
    Auth(AuthError),
    Network(String),
    /// The server refused a command (other than login).
    Server(String),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(e) => write!(f, "{e}"),
            Self::Network(m) => write!(f, "Network error: {m}"),
            Self::Server(m) => write!(f, "Mail server error: {m}"),
        }
    }
}

impl ApiError {
    /// The full technical description, including the underlying cause, for
    /// the "Details" view. May include server text, so it's shown only on request.
    pub fn details(&self) -> String {
        format!("{self:?}")
    }

    /// Short, non-sensitive name used for logging.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Auth(e) => e.kind(),
            Self::Network(_) => "network",
            Self::Server(_) => "server",
        }
    }

    /// True if this error likely indicates a dropped/idle TCP or IMAP session
    /// that can be transparently retried on a fresh connection.
    pub fn is_connection_error(&self) -> bool {
        matches!(self, Self::Network(_))
    }
}

impl From<AuthError> for ApiError {
    fn from(e: AuthError) -> Self {
        Self::Auth(e)
    }
}

fn map_imap_error(e: imap::Error) -> ApiError {
    use imap::Error as E;
    match e {
        E::Io(io) => ApiError::Network(io.to_string()),
        E::RustlsHandshake(_) => ApiError::Network("TLS handshake with the mail server failed".into()),
        E::ConnectionLost => ApiError::Network("connection to the mail server was lost".into()),
        // Servers send BYE when closing an idle connection; treat as a network drop so the pool reconnects.
        E::Bye(bye) => ApiError::Network(format!("server closed the connection ({})", bye.information)),
        E::No(no) => ApiError::Server(no.information),
        E::Bad(bad) => ApiError::Server(bad.information),
        other => ApiError::Server(format!("unexpected response ({other:?})")),
    }
}

/// How to log in.
pub enum Login<'a> {
    /// Gmail App Password (IMAP `LOGIN`).
    Password(&'a str),
    /// OAuth access token (IMAP `AUTHENTICATE XOAUTH2`).
    Token(&'a str),
}

/// SASL XOAUTH2, as used by Gmail and Outlook.
struct XOAuth2<'a> {
    user: &'a str,
    token: &'a str,
}

impl imap::Authenticator for XOAuth2<'_> {
    type Response = String;
    fn process(&self, challenge: &[u8]) -> String {
        if challenge.is_empty() {
            format!("user={}\x01auth=Bearer {}\x01\x01", self.user, self.token)
        } else {
            // A non-empty challenge carries an error; an empty reply lets the
            // server finish with NO.
            String::new()
        }
    }
}

/// An authenticated, reusable IMAP connection to one account.
///
/// Caches discovered special mailboxes (Trash, All Mail, searchable folders) and
/// tracks the currently open mailbox so consecutive operations avoid redundant
/// `LIST` and `SELECT`/`EXAMINE` round-trips.
pub struct MailClient {
    session: ImapSession,
    provider: Provider,
    /// Currently open mailbox name and whether it's open read-write (`SELECT`).
    open_mailbox: Option<(String, bool)>,
    folders_cache: Option<Vec<(String, Vec<NameAttribute<'static>>)>>,
    trash_cache: Option<String>,
    all_mail_cache: Option<String>,
}

impl MailClient {
    /// Connect over TLS and log in. A wrong App Password (Gmail) gives
    /// `Rejected`; a refused OAuth token (Outlook) gives `ImapRefused`.
    pub fn connect(email: &str, provider: Provider, login: Login<'_>) -> Result<Self, ApiError> {
        let client = imap::ClientBuilder::new(provider.imap_host(), IMAP_PORT)
            .mode(imap::ConnectionMode::Tls)
            .connect()
            .map_err(map_imap_error)?;
        let session = match login {
            Login::Password(password) => client.login(email, password).map_err(|(e, _client)| match e {
                imap::Error::No(_) => ApiError::Auth(AuthError::Rejected(provider)),
                // The password contained characters IMAP can't send; it can't be an App Password.
                imap::Error::Validate(_) => ApiError::Auth(AuthError::Rejected(provider)),
                other => map_imap_error(other),
            })?,
            Login::Token(token) => client
                .authenticate("XOAUTH2", &XOAuth2 { user: email, token })
                .map_err(|(e, _client)| match e {
                    imap::Error::No(_) => ApiError::Auth(AuthError::ImapRefused),
                    other => map_imap_error(other),
                })?,
        };
        Ok(Self {
            session,
            provider,
            open_mailbox: None,
            folders_cache: None,
            trash_cache: None,
            all_mail_cache: None,
        })
    }

    fn examine_fresh(&mut self, mailbox: &str) -> Result<imap::types::Mailbox, ApiError> {
        self.open_mailbox = None;
        let mb = self.session.examine(mailbox).map_err(map_imap_error)?;
        self.open_mailbox = Some((mailbox.to_owned(), false));
        Ok(mb)
    }

    fn ensure_examined(&mut self, mailbox: &str) -> Result<(), ApiError> {
        if self.open_mailbox.as_ref().is_some_and(|(m, rw)| m == mailbox && !*rw) {
            return Ok(());
        }
        self.examine_fresh(mailbox)?;
        Ok(())
    }

    fn ensure_selected(&mut self, mailbox: &str) -> Result<(), ApiError> {
        if self.open_mailbox.as_ref().is_some_and(|(m, rw)| m == mailbox && *rw) {
            return Ok(());
        }
        self.open_mailbox = None;
        self.session.select(mailbox).map_err(map_imap_error)?;
        self.open_mailbox = Some((mailbox.to_owned(), true));
        Ok(())
    }

    fn select_fresh(&mut self, mailbox: &str) -> Result<imap::types::Mailbox, ApiError> {
        self.open_mailbox = None;
        let mb = self.session.select(mailbox).map_err(map_imap_error)?;
        self.open_mailbox = Some((mailbox.to_owned(), true));
        Ok(mb)
    }

    /// Open INBOX read-only and return how many messages it holds.
    /// Used to confirm the account works after signing in.
    pub fn inbox_count(&mut self) -> Result<u32, ApiError> {
        let mailbox = self.examine_fresh("INBOX")?;
        Ok(mailbox.exists)
    }

    /// Bring the INBOX up to date, given the UIDs already loaded (`known`) and
    /// the previously observed `uid_validity`.
    ///
    /// Fetches ONLY headers + `BODYSTRUCTURE` (no full bodies) so the inbox list
    /// updates in a single small round-trip, and avoids `UID SEARCH ALL` completely.
    pub fn sync_inbox(
        &mut self,
        known: &[u32],
        known_uid_validity: Option<u32>,
        page: u32,
    ) -> Result<InboxSync, ApiError> {
        let mailbox = self.examine_fresh("INBOX")?;
        let total = mailbox.exists as usize;
        let uid_validity = mailbox.uid_validity;

        if total == 0 {
            return Ok(InboxSync {
                replace: true,
                new: Vec::new(),
                removed: Vec::new(),
                unread: Vec::new(),
                total: 0,
                uid_validity,
            });
        }

        let validity_changed = match (known_uid_validity, uid_validity) {
            (Some(old), Some(new)) => old != new,
            _ => false,
        };

        let page_u32 = page.max(1);
        if known.is_empty() || validity_changed {
            let start = mailbox.exists.saturating_sub(page_u32 - 1).max(1);
            let range = format!("{start}:{}", mailbox.exists);
            return Ok(InboxSync {
                replace: true,
                new: self.fetch_list_seq(&range)?,
                removed: Vec::new(),
                unread: Vec::new(),
                total,
                uid_validity,
            });
        }

        let newest_known = known.iter().copied().max().unwrap_or(0);
        // Fast path: if UIDNEXT <= newest_known + 1, no newer message can exist.
        let newer: Vec<u32> = if mailbox.uid_next.is_some_and(|next| next <= newest_known.saturating_add(1)) {
            Vec::new()
        } else {
            let mut found: Vec<u32> = self
                .session
                .uid_search(format!("UID {}:*", newest_known.saturating_add(1)))
                .map_err(map_imap_error)?
                .into_iter()
                // IMAP `UID n:*` always includes the highest UID even if <= newest_known.
                .filter(|&u| u > newest_known)
                .collect();
            found.sort_unstable();
            found
        };

        if newer.len() > page_u32 as usize {
            let start = mailbox.exists.saturating_sub(page_u32 - 1).max(1);
            let range = format!("{start}:{}", mailbox.exists);
            return Ok(InboxSync {
                replace: true,
                new: self.fetch_list_seq(&range)?,
                removed: Vec::new(),
                unread: Vec::new(),
                total,
                uid_validity,
            });
        }

        // Single round-trip both refreshes unread flags AND detects removed UIDs:
        // RFC 3501 omits expunged UIDs from `UID FETCH <set>`.
        let flags = self
            .session
            .uid_fetch(uid_set(known), "(UID FLAGS)")
            .map_err(map_imap_error)?;
        let mut seen = HashSet::with_capacity(flags.len());
        let mut unread = Vec::with_capacity(flags.len());
        for f in flags.iter() {
            if let Some(uid) = f.uid {
                seen.insert(uid);
                unread.push((uid, is_unread(f.flags())));
            }
        }
        let removed: Vec<u32> = known.iter().copied().filter(|u| !seen.contains(u)).collect();

        // If every previously cached UID was deleted elsewhere but INBOX isn't empty,
        // reload the newest page directly so the inbox isn't left blank.
        if seen.is_empty() && newer.is_empty() && total > 0 {
            let start = mailbox.exists.saturating_sub(page_u32 - 1).max(1);
            let range = format!("{start}:{}", mailbox.exists);
            return Ok(InboxSync {
                replace: true,
                new: self.fetch_list_seq(&range)?,
                removed: Vec::new(),
                unread: Vec::new(),
                total,
                uid_validity,
            });
        }

        Ok(InboxSync {
            replace: false,
            new: self.fetch_list_uids(&newer)?,
            removed,
            unread,
            total,
            uid_validity,
        })
    }

    /// Fetch up to `page` INBOX messages older than UID `oldest` (headers + BODYSTRUCTURE).
    /// Returns the messages and the current INBOX size.
    pub fn fetch_older(&mut self, oldest: u32, page: u32) -> Result<(Vec<Message>, usize), ApiError> {
        let mailbox = self.examine_fresh("INBOX")?;
        let total = mailbox.exists as usize;
        if oldest <= 1 || total == 0 {
            return Ok((Vec::new(), total));
        }
        let page_u32 = page.max(1);

        // Fast path: ask for `oldest`'s sequence number so we can fetch the preceding
        // `page` sequence numbers directly without scanning all older UIDs.
        if let Ok(fetched) = self.session.uid_fetch(oldest.to_string(), "(UID)")
            && let Some(f) = fetched.iter().find(|f| f.uid == Some(oldest))
        {
            let seq = f.message;
            if seq <= 1 {
                return Ok((Vec::new(), total));
            }
            let end = seq - 1;
            let start = end.saturating_sub(page_u32 - 1).max(1);
            let range = format!("{start}:{end}");
            return Ok((self.fetch_list_seq(&range)?, total));
        }

        // Fallback if `oldest` was deleted on the server since it was loaded.
        let mut older: Vec<u32> = self
            .session
            .uid_search(format!("UID 1:{}", oldest - 1))
            .map_err(map_imap_error)?
            .into_iter()
            .filter(|&u| u < oldest)
            .collect();
        older.sort_unstable();
        let uids = &older[older.len().saturating_sub(page_u32 as usize)..];
        Ok((self.fetch_list_uids(uids)?, total))
    }

    /// Fetch minimal headers + `BODYSTRUCTURE` for a sequence range (`"start:end"`).
    fn fetch_list_seq(&mut self, seq_set: &str) -> Result<Vec<Message>, ApiError> {
        let fetched = self
            .session
            .fetch(seq_set, LIST_FETCH_QUERY)
            .map_err(map_imap_error)?;
        Ok(parse_list_fetches(&fetched))
    }

    /// Fetch minimal headers + `BODYSTRUCTURE` for explicit UIDs.
    fn fetch_list_uids(&mut self, uids: &[u32]) -> Result<Vec<Message>, ApiError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let fetched = self
            .session
            .uid_fetch(uid_set(uids), LIST_FETCH_QUERY)
            .map_err(map_imap_error)?;
        Ok(parse_list_fetches(&fetched))
    }

    /// Fetch readable text bodies for a batch of INBOX messages.
    ///
    /// Uses `BodyPartHint` (from `BODYSTRUCTURE`) to download ONLY the text/plain
    /// or text/html MIME part, batching messages that share the same part path
    /// into a single IMAP round-trip and skipping attachments altogether.
    /// Returns the decoded body for every requested UID.
    pub fn fetch_bodies(
        &mut self,
        targets: &[(u32, Option<BodyPartHint>, u32)],
    ) -> Result<Vec<(u32, BodyText)>, ApiError> {
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_examined("INBOX")?;

        let parser = MessageParser::new();
        let mut results: HashMap<u32, BodyText> = HashMap::with_capacity(targets.len());
        let mut by_section: BTreeMap<String, Vec<(u32, BodyPartHint, u32)>> = BTreeMap::new();
        let mut fallback_uids: Vec<u32> = Vec::new();

        for (uid, hint, size) in targets {
            match hint {
                Some(h) if !h.section.is_empty() && h.octets <= MAX_BODY_BYTES => {
                    by_section
                        .entry(h.section_str())
                        .or_default()
                        .push((*uid, h.clone(), *size));
                }
                Some(_) => {
                    // Text part itself is over MAX_BODY_BYTES; mark loaded with empty body.
                    results.insert(*uid, BodyText::default());
                }
                None => {
                    if *size == 0 || *size <= MAX_BODY_BYTES {
                        fallback_uids.push(*uid);
                    } else {
                        results.insert(*uid, BodyText::default());
                    }
                }
            }
        }

        // Batch targeted MIME part fetches by section path (e.g. "1", "1.1", "1.2").
        for (section_str, group) in by_section {
            let uids: Vec<u32> = group.iter().map(|(u, _, _)| *u).collect();
            let hints: HashMap<u32, (&BodyPartHint, u32)> =
                group.iter().map(|(u, h, s)| (*u, (h, *s))).collect();
            let section_path = SectionPath::Part(group[0].1.section.clone(), None);
            let query = format!("(UID BODY.PEEK[{section_str}])");
            let fetched = self
                .session
                .uid_fetch(uid_set(&uids), &query)
                .map_err(map_imap_error)?;
            for f in fetched.iter() {
                let Some(uid) = f.uid else { continue };
                let Some((hint, size)) = hints.get(&uid) else { continue };
                if let Some(raw) = f.section(&section_path).or_else(|| {
                    (hint.section.as_slice() == [1]).then(|| f.text()).flatten()
                }) {
                    results.insert(uid, decode_body_part(&parser, hint, raw));
                } else if *size <= MAX_BODY_BYTES {
                    fallback_uids.push(uid);
                } else {
                    results.insert(uid, BodyText::default());
                }
            }
            // Any UID the server omitted (e.g. deleted in the meantime) or didn't return section data for.
            for (uid, _, size) in &group {
                if !results.contains_key(uid) && !fallback_uids.contains(uid) {
                    if *size <= MAX_BODY_BYTES {
                        // Could have been deleted; don't re-fetch unless we got a response.
                        results.insert(*uid, BodyText::default());
                    } else {
                        results.insert(*uid, BodyText::default());
                    }
                }
            }
        }

        // Fallback for messages without a usable BODYSTRUCTURE hint.
        if !fallback_uids.is_empty() {
            fallback_uids.sort_unstable();
            fallback_uids.dedup();
            let fetched = self
                .session
                .uid_fetch(uid_set(&fallback_uids), "(UID BODY.PEEK[])")
                .map_err(map_imap_error)?;
            for f in fetched.iter() {
                let Some(uid) = f.uid else { continue };
                if let Some(raw) = f.body() {
                    let msg = parse_message(&parser, uid, raw, false);
                    results.insert(uid, BodyText { text: msg.body, snippet: msg.snippet, rich: msg.rich });
                } else {
                    results.insert(uid, BodyText::default());
                }
            }
            for uid in fallback_uids {
                results.entry(uid).or_default();
            }
        }

        Ok(targets
            .iter()
            .filter_map(|(uid, _, _)| results.remove(uid).map(|b| (*uid, b)))
            .collect())
    }

    /// Fetch only the minimal headers needed for search preview or verification.
    fn fetch_headers(&mut self, uids: &[u32], from_only: bool) -> Result<Vec<Message>, ApiError> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let query = if from_only { FROM_ONLY_HEADER_QUERY } else { PREVIEW_HEADER_QUERY };
        let parser = MessageParser::new();
        let mut messages = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(HEADER_BATCH) {
            let fetched = self
                .session
                .uid_fetch(uid_set(chunk), query)
                .map_err(map_imap_error)?;
            for f in fetched.iter() {
                let Some(uid) = f.uid else { continue };
                let mut m = parse_message(&parser, uid, f.header().unwrap_or_default(), is_unread(f.flags()));
                m.body_loaded = false;
                messages.push(m);
            }
        }
        Ok(messages)
    }

    /// All folders, with their attributes (cached per connection).
    fn folders(&mut self) -> Result<&[(String, Vec<NameAttribute<'static>>)], ApiError> {
        if self.folders_cache.is_none() {
            let names = self.session.list(None, Some("*")).map_err(map_imap_error)?;
            let list = names
                .iter()
                .map(|n| (n.name().to_owned(), n.attributes().iter().map(|a| a.clone().into_owned()).collect()))
                .collect();
            self.folders_cache = Some(list);
        }
        Ok(self.folders_cache.as_deref().unwrap_or(&[]))
    }

    /// Name of the folder with a special-use attribute (e.g. `\Trash`), or, if
    /// the server doesn't mark one, the first folder named one of `fallback`.
    /// Gmail localizes these names, so they're looked up rather than hard-coded.
    fn special_mailbox(&mut self, want: NameAttribute<'static>, fallback: &[&str]) -> Result<String, ApiError> {
        let folders = self.folders()?;
        folders
            .iter()
            .find(|(_, attrs)| attrs.contains(&want))
            .or_else(|| {
                fallback
                    .iter()
                    .find_map(|f| folders.iter().find(|(name, _)| name.eq_ignore_ascii_case(f)))
            })
            .map(|(name, _)| name.clone())
            .ok_or_else(|| ApiError::Server(format!("the server did not report a {want:?} folder")))
    }

    fn trash_mailbox(&mut self) -> Result<String, ApiError> {
        if let Some(cached) = &self.trash_cache {
            return Ok(cached.clone());
        }
        let name = self.special_mailbox(NameAttribute::Trash, &["Deleted Items", "Deleted", "Trash"])?;
        self.trash_cache = Some(name.clone());
        Ok(name)
    }

    fn all_mail_mailbox(&mut self) -> Result<String, ApiError> {
        if let Some(cached) = &self.all_mail_cache {
            return Ok(cached.clone());
        }
        let name = self.special_mailbox(NameAttribute::All, &[])?;
        self.all_mail_cache = Some(name.clone());
        Ok(name)
    }

    /// Folders an Outlook account-wide search covers: everything selectable
    /// except Deleted Items, Junk and Outlook's internal folders. This mirrors
    /// Gmail's All Mail, which excludes Trash and Spam.
    fn searchable_folders(&mut self, inbox_only: bool) -> Result<Vec<String>, ApiError> {
        if inbox_only {
            return Ok(vec!["INBOX".into()]);
        }
        let skip_names = ["deleted items", "deleted", "trash", "junk email", "junk", "outbox"];
        Ok(self
            .folders()?
            .iter()
            .filter(|(name, attrs)| {
                let lower = name.to_lowercase();
                !attrs.iter().any(|a| matches!(a, NameAttribute::NoSelect | NameAttribute::Trash | NameAttribute::Junk))
                    && !skip_names.contains(&lower.as_str())
                    && !lower.starts_with("sync issues")
            })
            .map(|(name, _)| name.clone())
            .collect())
    }

    /// Count the messages matching a search anywhere in the account, and
    /// return up to `sample` of the newest ones (headers only — no body download).
    pub fn search_all_mail(&mut self, search: &Search, sample: usize) -> Result<(usize, Vec<Message>), ApiError> {
        match self.provider {
            Provider::Gmail => {
                let all_mail = self.all_mail_mailbox()?;
                self.examine_fresh(&all_mail)?;
                let mut uids = self.gmail_search(search)?;
                uids.sort_unstable();
                let newest = &uids[uids.len().saturating_sub(sample)..];
                let mut preview = self.fetch_headers(newest, false)?;
                preview.sort_by_key(|m| std::cmp::Reverse(m.date));
                Ok((uids.len(), preview))
            }
            Provider::Outlook => {
                let mut count = 0;
                let mut found = Vec::new();
                for folder in self.searchable_folders(search.inbox_only)? {
                    self.examine_fresh(&folder)?;
                    let matched = self.verified_search(search)?;
                    count += matched.len();
                    found.extend(matched);
                }
                found.sort_by_key(|m| std::cmp::Reverse(m.date));
                found.truncate(sample);
                Ok((count, found))
            }
        }
    }

    /// Move every message matching a search (anywhere in the account) to the
    /// Trash / Deleted Items folder. Returns how many were moved.
    pub fn trash_matching(&mut self, search: &Search) -> Result<usize, ApiError> {
        self.trash_matching_with_progress(search, &mut |_, _| {})
    }

    /// [`Self::trash_matching`], calling `progress(fraction, moved)` as it goes.
    /// `fraction` runs from 0 to 1 over the whole account.
    pub fn trash_matching_with_progress(
        &mut self,
        search: &Search,
        progress: &mut dyn FnMut(f32, usize),
    ) -> Result<usize, ApiError> {
        let trash = self.trash_mailbox()?;
        match self.provider {
            Provider::Gmail => {
                let all_mail = self.all_mail_mailbox()?;
                self.select_fresh(&all_mail)?;
                let mut uids = self.gmail_search(search)?;
                uids.sort_unstable();
                if uids.is_empty() {
                    progress(1.0, 0);
                    return Ok(0);
                }
                let total = uids.len() as f32;
                self.move_uids(&uids, &trash, &mut |moved| progress(moved as f32 / total, moved))?;
                progress(1.0, uids.len());
                Ok(uids.len())
            }
            Provider::Outlook => {
                let folders = self.searchable_folders(search.inbox_only)?;
                let n = folders.len().max(1) as f32;
                let mut moved = 0;
                for (i, folder) in folders.iter().enumerate() {
                    progress(i as f32 / n, moved);
                    let mb = self.select_fresh(folder)?;
                    if mb.exists == 0 {
                        continue;
                    }
                    let uids: Vec<u32> = self.verified_search(search)?.iter().map(|m| m.uid).collect();
                    if uids.is_empty() {
                        continue;
                    }
                    let len = uids.len() as f32;
                    self.move_uids(&uids, &trash, &mut |done| {
                        progress((i as f32 + done as f32 / len) / n, moved + done)
                    })?;
                    moved += uids.len();
                }
                progress(1.0, moved);
                Ok(moved)
            }
        }
    }

    /// Move every message in the account to Trash (Gmail: All Mail; Outlook: the
    /// same folders as an account-wide search). Returns how many were moved.
    /// `progress(fraction, moved)` is called as it goes.
    pub fn trash_everything_with_progress(&mut self, progress: &mut dyn FnMut(f32, usize)) -> Result<usize, ApiError> {
        let trash = self.trash_mailbox()?;
        let folders = match self.provider {
            Provider::Gmail => vec![self.all_mail_mailbox()?],
            Provider::Outlook => self.searchable_folders(false)?,
        };
        let n = folders.len().max(1) as f32;
        let mut moved = 0;
        for (i, folder) in folders.iter().enumerate() {
            progress(i as f32 / n, moved);
            let mb = self.select_fresh(folder)?;
            if mb.exists == 0 {
                continue;
            }
            let mut uids: Vec<u32> = self.session.uid_search("ALL").map_err(map_imap_error)?.into_iter().collect();
            uids.sort_unstable();
            let len = uids.len().max(1) as f32;
            self.move_uids(&uids, &trash, &mut |done| progress((i as f32 + done as f32 / len) / n, moved + done))?;
            moved += uids.len();
        }
        progress(1.0, moved);
        Ok(moved)
    }

    /// Move specific INBOX messages to Trash.
    pub fn trash_inbox_uids(&mut self, uids: &[u32]) -> Result<usize, ApiError> {
        if uids.is_empty() {
            return Ok(0);
        }
        let trash = self.trash_mailbox()?;
        self.ensure_selected("INBOX")?;
        self.move_uids(uids, &trash, &mut |_| {})?;
        Ok(uids.len())
    }

    /// `on_batch` gets the running total moved after each batch.
    fn move_uids(&mut self, uids: &[u32], mailbox: &str, on_batch: &mut dyn FnMut(usize)) -> Result<(), ApiError> {
        // Batches keep each UID MOVE well under server line-length limits
        // and make a failure affect only one batch.
        let mut moved = 0;
        for chunk in uids.chunks(MOVE_BATCH) {
            self.session.uid_mv(uid_set(chunk), mailbox).map_err(map_imap_error)?;
            moved += chunk.len();
            on_batch(moved);
        }
        Ok(())
    }

    /// UID SEARCH using Gmail's own search syntax (`X-GM-RAW`).
    fn gmail_search(&mut self, search: &Search) -> Result<Vec<u32>, ApiError> {
        // Never turn an empty filter into "match everything".
        let query = search
            .gmail_query()
            .ok_or_else(|| ApiError::Server("refusing to run an empty search".into()))?;
        if query.contains(['\r', '\n']) {
            return Err(ApiError::Server("search can't contain line breaks".into()));
        }
        let quoted = format!("\"{}\"", query.replace('\\', "\\\\").replace('"', "\\\""));
        let uids = self
            .session
            .uid_search(format!("X-GM-RAW {quoted}"))
            .map_err(map_imap_error)?;
        Ok(uids.into_iter().collect())
    }

    /// Standard IMAP search in the open folder, with every hit re-checked
    /// against its headers. Returns the matches, parsed from their headers.
    fn verified_search(&mut self, search: &Search) -> Result<Vec<Message>, ApiError> {
        let criteria = search
            .imap_criteria(Local::now().date_naive())
            .ok_or_else(|| ApiError::Server("refusing to run an empty search".into()))?;
        let mut uids = Vec::new();
        for c in criteria {
            uids.extend(self.session.uid_search(c).map_err(map_imap_error)?);
        }
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        uids.sort_unstable();
        uids.dedup();
        let from_only = search.subject.is_empty() && search.older_than_days == 0;
        let now = Local::now();
        Ok(self
            .fetch_headers(&uids, from_only)?
            .into_iter()
            .filter(|m| search.matches(m, now))
            .collect())
    }

    pub fn logout(mut self) {
        let _ = self.session.logout();
    }
}

/// Result of [`MailClient::sync_inbox`].
#[derive(Debug, Default)]
pub struct InboxSync {
    /// Discard the current list and use `new` instead.
    pub replace: bool,
    /// Newly fetched messages (headers + `BODYSTRUCTURE`), newest first.
    pub new: Vec<Message>,
    /// Known UIDs no longer in INBOX (deleted or archived elsewhere).
    pub removed: Vec<u32>,
    /// Current unread state of known UIDs.
    pub unread: Vec<(u32, bool)>,
    /// Number of messages in INBOX.
    pub total: usize,
    /// Server UIDVALIDITY of INBOX, used to detect mailbox rebuilds.
    pub uid_validity: Option<u32>,
}

fn is_unread(flags: &[imap::types::Flag<'_>]) -> bool {
    !flags.iter().any(|f| matches!(f, imap::types::Flag::Seen))
}

fn parse_list_fetches(fetched: &imap::types::Fetches) -> Vec<Message> {
    let parser = MessageParser::new();
    let mut messages = Vec::with_capacity(fetched.len());
    for f in fetched.iter() {
        let Some(uid) = f.uid else { continue };
        let raw = f.header().unwrap_or_default();
        let mut msg = parse_message(&parser, uid, raw, is_unread(f.flags()));
        msg.size = f.size.unwrap_or(0);
        msg.body_loaded = false;
        msg.body_part = f.bodystructure().and_then(pick_text_part);
        messages.push(msg);
    }
    messages.sort_by_key(|m| std::cmp::Reverse(m.date));
    messages
}

/// Choose the best readable text MIME part (`text/plain` preferred over `text/html`)
/// from an IMAP `BODYSTRUCTURE`, ignoring attachments.
fn pick_text_part(bs: &BodyStructure<'_>) -> Option<BodyPartHint> {
    let mut plain: Option<BodyPartHint> = None;
    let mut html: Option<BodyPartHint> = None;
    let mut path = Vec::new();
    walk_bodystructure(bs, &mut path, true, &mut plain, &mut html);
    // Prefer non-empty text/plain; fall back to text/html if plain is missing or empty.
    match (plain, html) {
        (Some(p), _) if p.octets > 0 => Some(p),
        (_, Some(h)) => Some(h),
        (Some(p), None) => Some(p),
        (None, None) => None,
    }
}

fn is_attachment(common: &BodyContentCommon<'_>) -> bool {
    common
        .disposition
        .as_ref()
        .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"))
}

fn charset_param(common: &BodyContentCommon<'_>) -> String {
    common
        .ty
        .params
        .as_ref()
        .and_then(|params| {
            params
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("charset"))
                .map(|(_, v)| v.trim().to_owned())
        })
        .unwrap_or_default()
}

fn encoding_name(enc: &ContentEncoding<'_>) -> String {
    match enc {
        ContentEncoding::SevenBit => "7bit".into(),
        ContentEncoding::EightBit => "8bit".into(),
        ContentEncoding::Binary => "binary".into(),
        ContentEncoding::Base64 => "base64".into(),
        ContentEncoding::QuotedPrintable => "quoted-printable".into(),
        ContentEncoding::Other(s) => s.trim().to_owned(),
    }
}

fn record_single_part(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
    path: &[u32],
    is_root: bool,
    plain: &mut Option<BodyPartHint>,
    html: &mut Option<BodyPartHint>,
) {
    if is_attachment(common) || !common.ty.ty.eq_ignore_ascii_case("text") {
        return;
    }
    let is_html = if common.ty.subtype.eq_ignore_ascii_case("plain") {
        false
    } else if common.ty.subtype.eq_ignore_ascii_case("html") {
        true
    } else {
        return;
    };
    let section = if is_root { vec![1] } else { path.to_vec() };
    let hint = BodyPartHint {
        section,
        is_html,
        charset: charset_param(common),
        encoding: encoding_name(&other.transfer_encoding),
        octets: other.octets,
    };
    if is_html {
        if html.as_ref().is_none_or(|h| h.octets == 0 && hint.octets > 0) {
            *html = Some(hint);
        }
    } else if plain.as_ref().is_none_or(|p| p.octets == 0 && hint.octets > 0) {
        *plain = Some(hint);
    }
}

fn walk_bodystructure(
    bs: &BodyStructure<'_>,
    path: &mut Vec<u32>,
    is_root: bool,
    plain: &mut Option<BodyPartHint>,
    html: &mut Option<BodyPartHint>,
) {
    match bs {
        BodyStructure::Text { common, other, .. } | BodyStructure::Basic { common, other, .. } => {
            record_single_part(common, other, path, is_root, plain, html);
        }
        BodyStructure::Multipart { bodies, .. } => {
            for (idx, child) in bodies.iter().enumerate() {
                path.push((idx + 1) as u32);
                walk_bodystructure(child, path, false, plain, html);
                path.pop();
            }
        }
        BodyStructure::Message { .. } => {}
    }
}

/// Decode a single fetched MIME text/html part using `mail_parser` (for full
/// charset + transfer-encoding support), converting HTML parts for display.
fn decode_body_part(parser: &MessageParser, hint: &BodyPartHint, raw: &[u8]) -> BodyText {
    if raw.is_empty() {
        return BodyText::default();
    }
    let subtype = if hint.is_html { "html" } else { "plain" };
    let mut synthetic = Vec::with_capacity(raw.len() + 128);
    if hint.charset.is_empty() {
        synthetic.extend_from_slice(format!("Content-Type: text/{subtype}; charset=utf-8\r\n").as_bytes());
    } else {
        synthetic.extend_from_slice(
            format!("Content-Type: text/{subtype}; charset=\"{}\"\r\n", hint.charset.replace('"', "")).as_bytes(),
        );
    }
    if !hint.encoding.is_empty() {
        synthetic.extend_from_slice(format!("Content-Transfer-Encoding: {}\r\n", hint.encoding).as_bytes());
    }
    synthetic.extend_from_slice(b"\r\n");
    synthetic.extend_from_slice(raw);
    match parser.parse(&synthetic) {
        Some(parsed) => body_text(&parsed),
        None => plain_body(String::from_utf8_lossy(raw).replace("\r\n", "\n")),
    }
}

/// Compact IMAP sequence set: `[1,2,3,7,9,10]` → `"1:3,7,9:10"`.
fn uid_set(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        let mut end = start;
        while i + 1 < sorted.len() && sorted[i + 1] == end + 1 {
            i += 1;
            end = sorted[i];
        }
        parts.push(if start == end { start.to_string() } else { format!("{start}:{end}") });
        i += 1;
    }
    parts.join(",")
}

/// Turn raw RFC 5322 bytes (full message or headers only) into a [`Message`].
fn parse_message(parser: &MessageParser, uid: u32, raw: &[u8], unread: bool) -> Message {
    let mut msg = Message {
        account: String::new(),
        uid,
        message_id: String::new(),
        from: None,
        to: vec![],
        cc: vec![],
        subject: String::new(),
        snippet: String::new(),
        body: String::new(),
        date: None,
        unread,
        size: raw.len().min(u32::MAX as usize) as u32,
        body_loaded: true,
        body_part: None,
        rich: None,
    };
    let Some(parsed) = parser.parse(raw) else {
        return msg;
    };
    let addresses = |list: Option<mail_parser::AddressList<'_>>| -> Vec<Address> {
        list.map(|l| {
            l.mailboxes()
                .filter_map(|mb| {
                    Some(Address {
                        name: mb.name().unwrap_or_default().trim().to_owned(),
                        email: mb.address()?.trim().to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
    };
    msg.from = addresses(parsed.from()).into_iter().next();
    msg.to = addresses(parsed.to());
    msg.cc = addresses(parsed.cc());
    msg.subject = parsed.subject().unwrap_or_default().trim().to_owned();
    msg.message_id = parsed.message_id().unwrap_or_default().to_owned();
    msg.date = parsed
        .date()
        .and_then(|d| Local.timestamp_opt(d.to_timestamp(), 0).single());
    let body = body_text(&parsed);
    msg.body = body.text;
    msg.snippet = body.snippet;
    msg.rich = body.rich;
    msg
}

/// The readable body: the text/plain part, or the HTML part converted for
/// display, with plain text for rules and AI prompts.
fn body_text(parsed: &mail_parser::Message<'_>) -> BodyText {
    let Some(part) = parsed.text_body().next() else {
        return BodyText::default();
    };
    let Some(text) = part.text() else {
        return BodyText::default();
    };
    match part.kind() {
        PartKind::Html => html_body(&text),
        _ => plain_body(text.replace("\r\n", "\n")),
    }
}

fn plain_body(text: String) -> BodyText {
    BodyText { snippet: snippet(&text), text, rich: None }
}

fn html_body(html: &str) -> BodyText {
    let (rich, hidden) = body::from_html(html);
    let visible = rich.plain_text(false);
    // The hidden preheader is the preview line the sender wrote for the inbox list.
    let snippet = snippet(&format!("{hidden} {visible}"));
    BodyText { text: rich.plain_text(true), snippet, rich: Some(rich) }
}

/// First `SNIPPET_LEN` characters of the body with whitespace collapsed.
pub fn snippet(body: &str) -> String {
    let mut out = String::with_capacity(SNIPPET_LEN.min(body.len()));
    let mut chars = 0usize;
    for word in body.split_whitespace() {
        if chars >= SNIPPET_LEN {
            out.push('…');
            break;
        }
        if !out.is_empty() {
            out.push(' ');
            chars += 1;
        }
        out.push_str(word);
        chars += word.chars().count();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use imap_proto::types::ContentType;
    use std::borrow::Cow;

    /// Talks to the real Gmail server: run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn bad_credentials_are_rejected() {
        let login = Login::Password("aaaabbbbccccdddd");
        match MailClient::connect("gatekeep.nonexistent.test@gmail.com", Provider::Gmail, login) {
            Err(ApiError::Auth(AuthError::Rejected(Provider::Gmail))) => {}
            Err(e) => panic!("expected Rejected, got {e:?}"),
            Ok(_) => panic!("expected Rejected, got a session"),
        }
    }

    #[test]
    fn uid_set_collapses_ranges() {
        assert_eq!(uid_set(&[9, 1, 2, 3, 7, 10, 2]), "1:3,7,9:10");
        assert_eq!(uid_set(&[5]), "5");
    }

    #[test]
    fn parses_plain_message() {
        let raw = b"From: \"Doe, Jane\" <jane@x.com>\r\nTo: me@y.com, Bob <bob@z.com>\r\n\
Subject: Hello there\r\nMessage-ID: <abc@x.com>\r\nDate: Tue, 3 Nov 2026 10:00:00 +0000\r\n\r\n\
Line one\r\nLine   two\r\n";
        let m = parse_message(&MessageParser::new(), 42, raw, true);
        assert_eq!(m.uid, 42);
        assert_eq!(m.message_id, "abc@x.com");
        let from = m.from.unwrap();
        assert_eq!((from.name.as_str(), from.email.as_str()), ("Doe, Jane", "jane@x.com"));
        assert_eq!(m.to.len(), 2);
        assert_eq!(m.subject, "Hello there");
        assert_eq!(m.body, "Line one\nLine   two\n");
        assert_eq!(m.snippet, "Line one Line two");
        assert!(m.date.is_some() && m.unread);
    }

    #[test]
    fn html_only_message_is_rendered_as_text() {
        let raw = b"From: a@b.com\r\nContent-Type: text/html\r\n\r\n<p>Hi <b>there</b></p>";
        let m = parse_message(&MessageParser::new(), 1, raw, false);
        assert!(m.body.contains("Hi") && !m.body.contains("<p>"), "{:?}", m.body);
    }

    #[test]
    fn headers_only_message_has_empty_body() {
        let raw = b"From: a@b.com\r\nSubject: Big attachment\r\n\r\n";
        let m = parse_message(&MessageParser::new(), 1, raw, false);
        assert_eq!(m.subject, "Big attachment");
        assert!(m.body.is_empty() && m.snippet.is_empty());
    }

    #[test]
    fn picks_text_part_from_multipart_bodystructure() {
        let text_part = |subtype: &'static str, octets: u32| BodyStructure::Text {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("TEXT"),
                    subtype: Cow::Borrowed(subtype),
                    params: Some(vec![(Cow::Borrowed("CHARSET"), Cow::Borrowed("UTF-8"))]),
                },
                disposition: None,
                language: None,
                location: None,
            },
            other: BodyContentSinglePart {
                id: None,
                md5: None,
                description: None,
                transfer_encoding: ContentEncoding::QuotedPrintable,
                octets,
            },
            lines: 10,
            extension: None,
        };
        let bs = BodyStructure::Multipart {
            common: BodyContentCommon {
                ty: ContentType { ty: Cow::Borrowed("MULTIPART"), subtype: Cow::Borrowed("MIXED"), params: None },
                disposition: None,
                language: None,
                location: None,
            },
            bodies: vec![BodyStructure::Multipart {
                common: BodyContentCommon {
                    ty: ContentType { ty: Cow::Borrowed("MULTIPART"), subtype: Cow::Borrowed("ALTERNATIVE"), params: None },
                    disposition: None,
                    language: None,
                    location: None,
                },
                bodies: vec![text_part("PLAIN", 120), text_part("HTML", 5000)],
                extension: None,
            }],
            extension: None,
        };
        let hint = pick_text_part(&bs).unwrap();
        assert_eq!(hint.section, vec![1, 1]);
        assert_eq!(hint.section_str(), "1.1");
        assert!(!hint.is_html);
        assert_eq!(hint.charset, "UTF-8");
        assert_eq!(hint.encoding, "quoted-printable");
    }

    #[test]
    fn decodes_quoted_printable_html_part() {
        let hint = BodyPartHint {
            section: vec![1, 2],
            is_html: true,
            charset: "utf-8".into(),
            encoding: "quoted-printable".into(),
            octets: 64,
        };
        let body = decode_body_part(&MessageParser::new(), &hint, b"<p>Caf=C3=A9 <b>sale</b></p>");
        assert_eq!(body.text, "Café sale");
        assert_eq!(body.rich.unwrap().blocks[0].spans[1].text, "sale");
    }

    #[test]
    fn snippet_truncates_long_text_in_linear_time() {
        let long = "café ".repeat(500);
        let s = snippet(&long);
        assert!(s.ends_with('…'));
        assert!(s.chars().count() <= SNIPPET_LEN + 10);
    }
}
