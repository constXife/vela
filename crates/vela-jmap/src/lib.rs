// SPDX-License-Identifier: MIT

//! JMAP transport layer for Vela (targeting Stalwart via RFC 8620 / 8621).
//!
//! Every list/load path uses JMAP result references so mailbox listing,
//! thread listing, and conversation loading each complete in a single HTTP
//! roundtrip.

pub mod store;

use std::collections::HashMap;
use std::fmt;

use jiff::Timestamp;
use jmap_client::core::set::SetObject;
use jmap_client::email::{self, Property as EmailProperty};
use jmap_client::thread::Property as ThreadProperty;
use vela_core::{
    Attachment, BlobId, Draft, EmailAddress, Identity, IdentityId, Mailbox, MailboxId, MailboxRole,
    Message, MessageId, ThreadId, ThreadSummary, VelaError,
};
use zeroize::{Zeroize, ZeroizeOnDrop};

const SUBMISSION_CAPABILITY: &str = "urn:ietf:params:jmap:submission";
/// JMAP body part id used for the single `text/plain` part of a draft.
const DRAFT_TEXT_PART: &str = "text";

/// Maximum inline blob size fetched automatically (10 MiB).
const MAX_INLINE_BLOB_BYTES: usize = 10 * 1024 * 1024;
/// Maximum explicit attachment download size (50 MiB).
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

/// Authentication credentials kept in memory and wiped on drop.
///
/// Intentionally does not derive `Debug` so secrets cannot leak into logs.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub enum JmapCredentials {
    Basic { username: String, password: String },
    Bearer { token: String },
}

impl fmt::Debug for JmapCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic { username, .. } => f
                .debug_struct("JmapCredentials::Basic")
                .field("username", username)
                .field("password", &"<redacted>")
                .finish(),
            Self::Bearer { .. } => f.write_str("JmapCredentials::Bearer(<redacted>)"),
        }
    }
}

/// Connection configuration for a single JMAP account.
#[derive(Clone, Debug)]
pub struct JmapConfig {
    /// Base URL of the Stalwart server (e.g. `https://yogg.example.com`).
    pub server_url: String,
    pub credentials: JmapCredentials,
}

impl JmapConfig {
    /// Load connection details from environment variables for prototyping:
    /// - `VELA_SERVER_URL`
    /// - `VELA_TOKEN` (Bearer) or `VELA_USERNAME` + `VELA_PASSWORD` (Basic)
    ///
    /// Returns `Ok(None)` when `VELA_SERVER_URL` is not set.
    pub fn from_env() -> Result<Option<Self>, VelaError> {
        let Ok(server_url) = std::env::var("VELA_SERVER_URL") else {
            return Ok(None);
        };
        let server_url = server_url.trim().to_string();
        if server_url.is_empty() {
            return Ok(None);
        }

        let credentials = if let Ok(token) = std::env::var("VELA_TOKEN") {
            JmapCredentials::Bearer { token }
        } else {
            let username = std::env::var("VELA_USERNAME").map_err(|_| {
                VelaError::Auth("VELA_USERNAME or VELA_TOKEN must be set".to_string())
            })?;
            let password = std::env::var("VELA_PASSWORD").map_err(|_| {
                VelaError::Auth("VELA_PASSWORD must be set when using VELA_USERNAME".to_string())
            })?;
            JmapCredentials::Basic { username, password }
        };

        Ok(Some(Self {
            server_url,
            credentials,
        }))
    }
}

/// Triage mutation requested by the presentation layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThreadMutation {
    MoveToMailbox(MailboxId),
    SetUnread(bool),
    SetFlagged(bool),
    RestoreMailboxes(Vec<MailboxId>),
}

/// JMAP state tokens tracked for incremental `/changes` synchronization.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStates {
    pub mailbox_state: Option<String>,
    pub email_state: Option<String>,
    pub thread_state: Option<String>,
}

/// Result of a batched `Mailbox/changes` + `Email/changes` + `Thread/changes` check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangesCheck {
    pub mailboxes_changed: bool,
    pub emails_changed: bool,
    pub threads_changed: bool,
    pub invalidated_threads: Vec<ThreadId>,
    pub new_states: SyncStates,
}

/// Live JMAP session handle wrapping `jmap-client`.
pub struct JmapSession {
    client: jmap_client::client::Client,
    http: reqwest::Client,
    server_url: String,
    credentials: JmapCredentials,
}

impl fmt::Debug for JmapSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JmapSession { .. }")
    }
}

impl JmapSession {
    /// Discover the JMAP session (`/.well-known/jmap`) and authenticate.
    pub async fn connect(config: &JmapConfig) -> Result<Self, VelaError> {
        validate_server_url(&config.server_url)?;
        let mut builder = jmap_client::client::Client::new();
        if let Some(host) = extract_host(&config.server_url) {
            builder = builder.follow_redirects([host]);
        }
        builder = match &config.credentials {
            JmapCredentials::Basic { username, password } => {
                builder.credentials((username.as_str(), password.as_str()))
            }
            JmapCredentials::Bearer { token } => builder.credentials(token.as_str()),
        };

        let client = builder
            .connect(&config.server_url)
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        validate_session_endpoints(&config.server_url, &client.session())?;

        let server_url_for_redirect = config.server_url.clone();
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() >= 5 {
                    return attempt.error("too many redirects");
                }
                match validate_session_url(
                    &server_url_for_redirect,
                    "redirect",
                    attempt.url().as_str(),
                ) {
                    Ok(()) => attempt.follow(),
                    Err(err) => attempt.error(err.to_string()),
                }
            }))
            .build()
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        tracing::info!(server = %config.server_url, "connected to JMAP server");
        Ok(Self {
            client,
            http,
            server_url: config.server_url.clone(),
            credentials: config.credentials.clone(),
        })
    }

    /// Access the underlying `jmap-client` instance for advanced calls.
    pub fn raw(&self) -> &jmap_client::client::Client {
        &self.client
    }

    /// Fetch all mailboxes in a single `Mailbox/get` request, sorted by role.
    pub async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, VelaError> {
        let (mailboxes, _) = self.list_mailboxes_with_state().await?;
        Ok(mailboxes)
    }

    /// Fetch all mailboxes along with the server's `Mailbox` JMAP state token.
    pub async fn list_mailboxes_with_state(&self) -> Result<(Vec<Mailbox>, String), VelaError> {
        let mut request = self.client.build();
        request.get_mailbox();
        let mut resp = request
            .send_get_mailbox()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let state = resp.state().to_string();
        let list = resp.take_list();

        let mut mailboxes: Vec<Mailbox> = list
            .into_iter()
            .filter_map(|mut mb| {
                let id = mb.take_id();
                if id.is_empty() {
                    return None;
                }
                let role = map_role(mb.role());
                Some(Mailbox {
                    id: MailboxId(id),
                    name: mb.name().unwrap_or_default().to_string(),
                    role,
                    parent_id: mb.parent_id().map(|p| MailboxId(p.to_string())),
                    unread_threads: mb.unread_threads() as u32,
                    total_threads: mb.total_threads() as u32,
                })
            })
            .collect();

        mailboxes.sort_by(|a, b| {
            a.role
                .sort_rank()
                .cmp(&b.role.sort_rank())
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok((mailboxes, state))
    }

    /// Fetch collapsed thread summaries for a mailbox in a single batched HTTP
    /// roundtrip (`Email/query` -> `Email/get` -> `Thread/get`).
    pub async fn list_threads(
        &self,
        mailbox_id: &MailboxId,
        limit: usize,
    ) -> Result<Vec<ThreadSummary>, VelaError> {
        let (threads, _) = self.list_threads_with_state(mailbox_id, limit).await?;
        Ok(threads)
    }

    /// Fetch collapsed thread summaries along with `Email` and `Thread` JMAP state tokens.
    pub async fn list_threads_with_state(
        &self,
        mailbox_id: &MailboxId,
        limit: usize,
    ) -> Result<(Vec<ThreadSummary>, SyncStates), VelaError> {
        let mut request = self.client.build();

        let query = request.query_email();
        query
            .filter(email::query::Filter::in_mailbox(&mailbox_id.0))
            .sort([email::query::Comparator::received_at().descending()])
            .limit(limit);
        query.arguments().collapse_threads(true);
        let email_ids_ref = query.result_reference();

        let get_emails = request.get_email();
        get_emails.ids_ref(email_ids_ref).properties([
            EmailProperty::Id,
            EmailProperty::ThreadId,
            EmailProperty::Subject,
            EmailProperty::Preview,
            EmailProperty::From,
            EmailProperty::To,
            EmailProperty::Cc,
            EmailProperty::ReceivedAt,
            EmailProperty::Keywords,
            EmailProperty::HasAttachment,
            EmailProperty::MailboxIds,
        ]);
        let thread_ids_ref = get_emails.result_reference(EmailProperty::ThreadId);

        request.get_thread().ids_ref(thread_ids_ref);

        let response = request
            .send()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        // Responses come back in call order: [0] Email/query, [1] Email/get, [2] Thread/get.
        let mut responses = response.unwrap_method_responses();
        if responses.len() < 3 {
            return Err(VelaError::Transport(
                "incomplete JMAP response for list_threads".into(),
            ));
        }

        let threads_resp = responses
            .pop()
            .unwrap()
            .unwrap_get_thread()
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let emails_resp = responses
            .pop()
            .unwrap()
            .unwrap_get_email()
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let query_resp = responses
            .pop()
            .unwrap()
            .unwrap_query_email()
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        let thread_counts: HashMap<String, u32> = threads_resp
            .list()
            .iter()
            .map(|t| (t.id().to_string(), t.email_ids().len() as u32))
            .collect();

        let mut email_map: HashMap<String, jmap_client::email::Email> = emails_resp
            .list()
            .iter()
            .filter_map(|e| e.id().map(|id| (id.to_string(), e.clone())))
            .collect();

        let mut summaries = Vec::with_capacity(query_resp.ids().len());
        for email_id in query_resp.ids() {
            let Some(email) = email_map.remove(email_id) else {
                continue;
            };
            let thread_id = email
                .thread_id()
                .map(str::to_string)
                .unwrap_or_else(|| email_id.clone());
            let message_count = thread_counts.get(&thread_id).copied().unwrap_or(1);
            let keywords = email.keywords();
            let unread = !keywords.contains(&"$seen");
            let flagged = keywords.contains(&"$flagged");

            summaries.push(ThreadSummary {
                id: ThreadId(thread_id),
                subject: email
                    .subject()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(No subject)")
                    .to_string(),
                snippet: email.preview().unwrap_or_default().to_string(),
                senders: map_addresses(email.from()),
                recipients: map_addresses(email.to())
                    .into_iter()
                    .chain(map_addresses(email.cc()))
                    .collect(),
                received_at: map_timestamp(email.received_at()),
                message_count,
                unread,
                flagged,
                has_attachments: email.has_attachment(),
                mailbox_ids: email
                    .mailbox_ids()
                    .into_iter()
                    .map(|id| MailboxId(id.to_string()))
                    .collect(),
            });
        }

        let states = SyncStates {
            mailbox_state: None,
            email_state: Some(emails_resp.state().to_string()),
            thread_state: Some(threads_resp.state().to_string()),
        };

        Ok((summaries, states))
    }

    /// Check for incremental server-side changes since `since` using a single
    /// batched `Mailbox/changes` + `Email/changes` + `Thread/changes` roundtrip.
    ///
    /// If any stored state token is missing or rejected by the server
    /// (`cannotCalculateChanges`), that resource is flagged as changed so the
    /// caller can fall back to a clean full refresh.
    pub async fn check_changes(&self, since: &SyncStates) -> Result<ChangesCheck, VelaError> {
        let mut request = self.client.build();
        let mut requested_mb = false;
        let mut requested_email = false;
        let mut requested_thread = false;

        if let Some(state) = since.mailbox_state.as_deref().filter(|s| !s.is_empty()) {
            request.changes_mailbox(state);
            requested_mb = true;
        }
        if let Some(state) = since.email_state.as_deref().filter(|s| !s.is_empty()) {
            request.changes_email(state);
            requested_email = true;
        }
        if let Some(state) = since.thread_state.as_deref().filter(|s| !s.is_empty()) {
            request.changes_thread(state);
            requested_thread = true;
        }

        if !requested_mb && !requested_email && !requested_thread {
            return Ok(ChangesCheck {
                mailboxes_changed: true,
                emails_changed: true,
                threads_changed: true,
                invalidated_threads: Vec::new(),
                new_states: SyncStates::default(),
            });
        }

        let response = request
            .send()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let mut responses = response.unwrap_method_responses().into_iter();

        let mut mailboxes_changed = !requested_mb;
        let mut emails_changed = !requested_email;
        let mut threads_changed = !requested_thread;
        let mut invalidated_threads = Vec::new();
        let mut new_states = since.clone();

        if requested_mb {
            match responses
                .next()
                .and_then(|r| r.unwrap_changes_mailbox().ok())
            {
                Some(ch) => {
                    mailboxes_changed = ch.has_more_changes()
                        || ch.total_changes() > 0
                        || ch.old_state() != ch.new_state();
                    new_states.mailbox_state = Some(ch.new_state().to_string());
                }
                None => {
                    mailboxes_changed = true;
                    new_states.mailbox_state = None;
                }
            }
        }

        if requested_email {
            match responses.next().and_then(|r| r.unwrap_changes_email().ok()) {
                Some(ch) => {
                    emails_changed = ch.has_more_changes()
                        || ch.total_changes() > 0
                        || ch.old_state() != ch.new_state();
                    new_states.email_state = Some(ch.new_state().to_string());
                }
                None => {
                    emails_changed = true;
                    new_states.email_state = None;
                }
            }
        }

        if requested_thread {
            match responses
                .next()
                .and_then(|r| r.unwrap_changes_thread().ok())
            {
                Some(ch) => {
                    threads_changed = ch.has_more_changes()
                        || ch.total_changes() > 0
                        || ch.old_state() != ch.new_state();
                    for id in ch
                        .created()
                        .iter()
                        .chain(ch.updated())
                        .chain(ch.destroyed())
                    {
                        invalidated_threads.push(ThreadId(id.clone()));
                    }
                    new_states.thread_state = Some(ch.new_state().to_string());
                }
                None => {
                    threads_changed = true;
                    new_states.thread_state = None;
                }
            }
        }

        Ok(ChangesCheck {
            mailboxes_changed,
            emails_changed,
            threads_changed,
            invalidated_threads,
            new_states,
        })
    }

    /// Fetch all messages in a thread with text & HTML body values in a single
    /// batched HTTP roundtrip (`Thread/get` -> `Email/get`).
    pub async fn load_conversation(&self, thread_id: &ThreadId) -> Result<Vec<Message>, VelaError> {
        let mut request = self.client.build();

        let get_thread = request.get_thread();
        get_thread.ids([thread_id.0.as_str()]);
        let email_ids_ref = get_thread.result_reference(ThreadProperty::EmailIds);

        let get_emails = request.get_email();
        get_emails.ids_ref(email_ids_ref).properties([
            EmailProperty::Id,
            EmailProperty::ThreadId,
            EmailProperty::Subject,
            EmailProperty::From,
            EmailProperty::To,
            EmailProperty::Cc,
            EmailProperty::ReplyTo,
            EmailProperty::MessageId,
            EmailProperty::References,
            EmailProperty::ReceivedAt,
            EmailProperty::Keywords,
            EmailProperty::TextBody,
            EmailProperty::HtmlBody,
            EmailProperty::BodyValues,
            EmailProperty::Attachments,
        ]);
        get_emails
            .arguments()
            .fetch_text_body_values(true)
            .fetch_html_body_values(true)
            .max_body_value_bytes(512 * 1024);

        let response = request
            .send()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        let mut responses = response.unwrap_method_responses();
        if responses.len() < 2 {
            return Err(VelaError::Transport(
                "incomplete JMAP response for load_conversation".into(),
            ));
        }

        let emails_resp = responses
            .pop()
            .unwrap()
            .unwrap_get_email()
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let thread_resp = responses
            .pop()
            .unwrap()
            .unwrap_get_thread()
            .map_err(|err| VelaError::Transport(err.to_string()))?;

        let ordered_ids: Vec<String> = thread_resp
            .list()
            .first()
            .map(|t| t.email_ids().iter().map(|s| s.to_string()).collect())
            .unwrap_or_default();

        let mut by_id: HashMap<String, jmap_client::email::Email> = emails_resp
            .list()
            .iter()
            .filter_map(|e| e.id().map(|id| (id.to_string(), e.clone())))
            .collect();

        let mut messages = Vec::with_capacity(ordered_ids.len());
        for id in ordered_ids {
            let Some(email) = by_id.remove(&id) else {
                continue;
            };
            let text_body = join_body_parts(&email, email.text_body());
            let html_body = join_body_parts(&email, email.html_body());
            let has_remote_images = html_body
                .as_deref()
                .map(quick_has_remote_images)
                .unwrap_or(false);

            let attachments = email
                .attachments()
                .unwrap_or(&[])
                .iter()
                .filter_map(|part| {
                    let blob_id = part.blob_id()?.to_string();
                    Some(Attachment {
                        blob_id: BlobId(blob_id),
                        name: part.name().map(str::to_string),
                        mime_type: part
                            .content_type()
                            .unwrap_or("application/octet-stream")
                            .to_string(),
                        size: part.size() as u64,
                        cid: part
                            .content_id()
                            .map(|c| c.trim_matches(|ch| ch == '<' || ch == '>').to_string()),
                        is_inline: part
                            .content_disposition()
                            .is_some_and(|d| d.eq_ignore_ascii_case("inline"))
                            || part.content_id().is_some(),
                    })
                })
                .collect();

            messages.push(Message {
                id: MessageId(id),
                thread_id: thread_id.clone(),
                subject: email
                    .subject()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("(No subject)")
                    .to_string(),
                from: map_addresses(email.from()),
                to: map_addresses(email.to()),
                cc: map_addresses(email.cc()),
                reply_to: map_addresses(email.reply_to()),
                internet_message_id: email.message_id().and_then(|ids| ids.first()).cloned(),
                references: email
                    .references()
                    .map(<[String]>::to_vec)
                    .unwrap_or_default(),
                received_at: map_timestamp(email.received_at()),
                unread: !email.keywords().contains(&"$seen"),
                text_body,
                html_body,
                attachments,
                has_remote_images,
            });
        }

        Ok(messages)
    }

    /// Apply a triage mutation to every message in a thread.
    pub async fn mutate_thread(
        &self,
        thread_id: &ThreadId,
        mutation: ThreadMutation,
    ) -> Result<(), VelaError> {
        let Some(thread) = self
            .client
            .thread_get(&thread_id.0)
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?
        else {
            return Ok(());
        };

        let email_ids = thread.email_ids();
        if email_ids.is_empty() {
            return Ok(());
        }

        let mut request = self.client.build();
        let set = request.set_email();
        for email_id in email_ids {
            let patch = set.update(email_id);
            match &mutation {
                ThreadMutation::MoveToMailbox(target) => {
                    patch.mailbox_ids([target.0.as_str()]);
                }
                ThreadMutation::SetUnread(unread) => {
                    patch.keyword("$seen", !unread);
                }
                ThreadMutation::SetFlagged(flagged) => {
                    patch.keyword("$flagged", *flagged);
                }
                ThreadMutation::RestoreMailboxes(mailboxes) => {
                    patch.mailbox_ids(mailboxes.iter().map(|m| m.0.as_str()));
                }
            }
        }

        request
            .send_set_email()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        Ok(())
    }

    /// Sending identities of the account (`Identity/get`).
    ///
    /// Fails when the server does not advertise JMAP submission, so callers
    /// can tell "cannot send from this account" apart from a transport error.
    pub async fn identities(&self) -> Result<Vec<Identity>, VelaError> {
        self.require_submission()?;
        let mut request = self.client.build();
        // jmap-client 0.3's `get_identity` omits `urn:ietf:params:jmap:submission`
        // from `using`, which RFC 8621 §6 requires for `Identity/get`.
        request.add_capability(jmap_client::URI::Submission);
        request.get_identity().properties([
            jmap_client::identity::Property::Id,
            jmap_client::identity::Property::Name,
            jmap_client::identity::Property::Email,
        ]);
        let mut response = request
            .send_get_identity()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        Ok(response
            .take_list()
            .into_iter()
            .filter_map(|identity| {
                Some(Identity {
                    id: IdentityId(identity.id()?.to_string()),
                    name: identity.name().unwrap_or_default().to_string(),
                    email: identity.email()?.to_string(),
                })
            })
            .collect())
    }

    /// Store `draft` in `drafts` as a new immutable Email, destroying the
    /// previous version `replaces` in the same `Email/set` call.
    pub async fn save_draft(
        &self,
        draft: &Draft,
        drafts: &MailboxId,
        replaces: Option<&MessageId>,
    ) -> Result<MessageId, VelaError> {
        let mut request = self.client.build();
        let set = request.set_email();
        let email = set.create();
        email
            .mailbox_ids([drafts.0.as_str()])
            .keywords(["$draft", "$seen"])
            .from([to_jmap_address(&draft.identity.address())])
            .to(draft.to.iter().map(to_jmap_address))
            .cc(draft.cc.iter().map(to_jmap_address))
            .bcc(draft.bcc.iter().map(to_jmap_address))
            .subject(draft.subject.as_str())
            .body_value(DRAFT_TEXT_PART.to_string(), draft.body.as_str())
            .text_body(
                email::EmailBodyPart::new()
                    .part_id(DRAFT_TEXT_PART)
                    .content_type("text/plain"),
            );
        if let Some(parent) = &draft.in_reply_to {
            email.in_reply_to([parent.as_str()]);
        }
        if !draft.references.is_empty() {
            email.references(draft.references.iter().map(String::as_str));
        }
        let create_id = email
            .create_id()
            .ok_or_else(|| VelaError::Other("Email/set create id missing".into()))?;
        if let Some(old) = replaces {
            set.destroy([old.0.as_str()]);
        }

        let mut response = request
            .send_set_email()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        let created = response
            .created(&create_id)
            .map_err(|err| VelaError::Transport(format!("saving draft failed: {err}")))?;
        if let Some(old) = replaces {
            response.destroyed(&old.0).map_err(|err| {
                VelaError::Transport(format!("removing previous draft failed: {err}"))
            })?;
        }
        created
            .id()
            .map(|id| MessageId(id.to_string()))
            .ok_or_else(|| VelaError::Transport("server returned a draft without an id".into()))
    }

    /// Submit a stored draft and, on success, file it from `drafts` into
    /// `sent` without the `$draft` keyword.
    ///
    /// Idempotent: a draft that no longer carries `$draft` has already been
    /// sent, so a retry after a lost response does not send it twice.
    pub async fn send_draft(
        &self,
        draft_id: &MessageId,
        identity_id: &IdentityId,
        drafts: &MailboxId,
        sent: &MailboxId,
    ) -> Result<(), VelaError> {
        self.require_submission()?;
        let email = self
            .client
            .email_get(&draft_id.0, Some([EmailProperty::Keywords]))
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?
            .ok_or_else(|| VelaError::Other(format!("draft {} no longer exists", draft_id.0)))?;
        if !email.keywords().contains(&"$draft") {
            tracing::info!(draft = %draft_id.0, "draft already sent; skipping submission");
            return Ok(());
        }

        let mut request = self.client.build();
        let set = request.set_email_submission();
        let create_id = set
            .create()
            .email_id(draft_id.0.as_str())
            .identity_id(identity_id.0.as_str())
            .create_id()
            .ok_or_else(|| VelaError::Other("EmailSubmission/set create id missing".into()))?;
        set.arguments()
            .on_success_update_email(&create_id)
            .mailbox_id(&drafts.0, false)
            .mailbox_id(&sent.0, true)
            .keyword("$draft", false);

        let mut response = request
            .send()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?
            .unwrap_method_responses();
        if response.is_empty() {
            return Err(VelaError::Transport(
                "empty JMAP response for EmailSubmission/set".into(),
            ));
        }
        response
            .remove(0)
            .unwrap_set_email_submission()
            .map_err(|err| VelaError::Transport(err.to_string()))?
            .created(&create_id)
            .map_err(|err| VelaError::Transport(format!("sending failed: {err}")))?;
        Ok(())
    }

    /// Permanently delete a stored draft (the compose window's Discard).
    pub async fn delete_draft(&self, draft_id: &MessageId) -> Result<(), VelaError> {
        self.client
            .email_destroy(&draft_id.0)
            .await
            .map_err(|err| VelaError::Transport(format!("deleting draft failed: {err}")))
    }

    fn require_submission(&self) -> Result<(), VelaError> {
        if self.client.session().has_capability(SUBMISSION_CAPABILITY) {
            Ok(())
        } else {
            Err(VelaError::Other(
                "this JMAP server does not support sending mail (no submission capability)".into(),
            ))
        }
    }

    /// Download a blob (inline image or attachment) with a size ceiling.
    pub async fn download_blob(&self, blob_id: &BlobId) -> Result<Vec<u8>, VelaError> {
        self.download_with_limit(blob_id, MAX_INLINE_BLOB_BYTES)
            .await
    }

    /// Download an explicit user-requested attachment up to 50 MiB.
    pub async fn download_attachment(&self, blob_id: &BlobId) -> Result<Vec<u8>, VelaError> {
        self.download_with_limit(blob_id, MAX_ATTACHMENT_BYTES)
            .await
    }

    async fn download_with_limit(
        &self,
        blob_id: &BlobId,
        limit: usize,
    ) -> Result<Vec<u8>, VelaError> {
        let session = self.client.session();
        let account_id = self.client.default_account_id();
        let url = session
            .download_url()
            .replace("{accountId}", account_id)
            .replace("{blobId}", &blob_id.0)
            .replace("{type}", "application%2Foctet-stream")
            .replace("{name}", "blob");
        validate_session_url(&self.server_url, "downloadUrl", &url)?;

        let req = self.http.get(&url);
        let req = match &self.credentials {
            JmapCredentials::Basic { username, password } => {
                req.basic_auth(username, Some(password))
            }
            JmapCredentials::Bearer { token } => req.bearer_auth(token),
        };

        let mut resp = req
            .send()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?;
        if !resp.status().is_success() {
            return Err(VelaError::Transport(format!(
                "blob download failed with HTTP {}",
                resp.status()
            )));
        }
        if let Some(content_len) = resp.content_length()
            && content_len > limit as u64
        {
            return Err(VelaError::Other(format!(
                "blob {} exceeds download limit ({content_len} bytes)",
                blob_id.0
            )));
        }

        let mut bytes = Vec::with_capacity(
            resp.content_length()
                .map(|n| (n as usize).min(limit))
                .unwrap_or(0),
        );
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|err| VelaError::Transport(err.to_string()))?
        {
            if bytes.len().saturating_add(chunk.len()) > limit {
                return Err(VelaError::Other(format!(
                    "blob {} exceeds download limit ({limit} bytes)",
                    blob_id.0
                )));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

fn map_role(role: jmap_client::mailbox::Role) -> MailboxRole {
    match role {
        jmap_client::mailbox::Role::Inbox => MailboxRole::Inbox,
        jmap_client::mailbox::Role::Archive => MailboxRole::Archive,
        jmap_client::mailbox::Role::Drafts => MailboxRole::Drafts,
        jmap_client::mailbox::Role::Sent => MailboxRole::Sent,
        jmap_client::mailbox::Role::Trash => MailboxRole::Trash,
        jmap_client::mailbox::Role::Junk => MailboxRole::Junk,
        jmap_client::mailbox::Role::Important
        | jmap_client::mailbox::Role::Other(_)
        | jmap_client::mailbox::Role::None => MailboxRole::Custom,
    }
}

fn map_addresses(addrs: Option<&[jmap_client::email::EmailAddress]>) -> Vec<EmailAddress> {
    addrs
        .unwrap_or(&[])
        .iter()
        .map(|a| EmailAddress {
            name: a.name().map(str::to_string),
            email: a.email().to_string(),
        })
        .collect()
}

fn to_jmap_address(addr: &EmailAddress) -> email::EmailAddress {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => (name, addr.email.as_str()).into(),
        None => addr.email.as_str().into(),
    }
}

fn map_timestamp(secs: Option<i64>) -> Timestamp {
    secs.and_then(|s| Timestamp::from_second(s).ok())
        .unwrap_or(Timestamp::UNIX_EPOCH)
}

fn join_body_parts(
    email: &jmap_client::email::Email,
    parts: Option<&[jmap_client::email::EmailBodyPart]>,
) -> Option<String> {
    let parts = parts?;
    let mut joined = String::new();
    for part in parts {
        if let Some(part_id) = part.part_id()
            && let Some(val) = email.body_value(part_id)
        {
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str(val.value());
        }
    }
    if joined.is_empty() {
        None
    } else {
        Some(joined)
    }
}

fn is_loopback_host(host: &str) -> bool {
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    unbracketed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

fn extract_host(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url.trim()).ok()?;
    parsed.host_str().map(str::to_string)
}

fn quick_has_remote_images(html: &str) -> bool {
    let lower = html.to_ascii_lowercase();
    lower.contains("src=\"http://")
        || lower.contains("src=\"https://")
        || lower.contains("src='http://")
        || lower.contains("src='https://")
        || lower.contains("url(http://")
        || lower.contains("url(https://")
}

/// Require `https://` for remote JMAP servers so credentials are never sent in
/// cleartext; allow `http://` only for loopback hosts during local testing.
pub fn validate_server_url(url: &str) -> Result<(), VelaError> {
    let parsed = reqwest::Url::parse(url.trim())
        .map_err(|err| VelaError::Auth(format!("Invalid JMAP server URL: {err}")))?;
    let host = parsed
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| VelaError::Auth("Server URL is missing a host".into()))?;

    match parsed.scheme() {
        "https" => Ok(()),
        "http" if is_loopback_host(host) => Ok(()),
        "http" => Err(VelaError::Auth(
            "Refusing insecure http:// JMAP server URL; use https:// (http:// is only allowed for localhost)".into(),
        )),
        _ => Err(VelaError::Auth(
            "JMAP server URL must start with https://".into(),
        )),
    }
}

/// Validate that JMAP session endpoints (`apiUrl`, `downloadUrl`, `uploadUrl`)
/// do not downgrade an HTTPS connection to cleartext HTTP (RFC 8620 §1.7).
pub fn validate_session_url(
    server_url: &str,
    endpoint_name: &str,
    endpoint_url: &str,
) -> Result<(), VelaError> {
    let server = reqwest::Url::parse(server_url.trim())
        .map_err(|err| VelaError::Auth(format!("Invalid JMAP server URL: {err}")))?;
    let endpoint = reqwest::Url::parse(endpoint_url.trim()).map_err(|err| {
        VelaError::Auth(format!(
            "JMAP session returned invalid {endpoint_name} URL: {err}"
        ))
    })?;
    let host = endpoint
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| {
            VelaError::Auth(format!(
                "JMAP session {endpoint_name} URL is missing a host"
            ))
        })?;

    match endpoint.scheme() {
        "https" => Ok(()),
        "http" if server.scheme() == "http" && is_loopback_host(host) => Ok(()),
        "http" => Err(VelaError::Auth(format!(
            "Refusing insecure http:// JMAP {endpoint_name} URL from session discovery"
        ))),
        scheme => Err(VelaError::Auth(format!(
            "Refusing unsupported scheme '{scheme}' in JMAP {endpoint_name} URL"
        ))),
    }
}

fn validate_session_endpoints(
    server_url: &str,
    session: &jmap_client::core::session::Session,
) -> Result<(), VelaError> {
    validate_session_url(server_url, "apiUrl", session.api_url())?;
    if !session.download_url().trim().is_empty() {
        validate_session_url(server_url, "downloadUrl", session.download_url())?;
    }
    if !session.upload_url().trim().is_empty() {
        validate_session_url(server_url, "uploadUrl", session.upload_url())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use vela_core::{Draft, EmailAddress, Identity, IdentityId, MailboxId, MessageId};

    use super::{
        JmapConfig, JmapCredentials, JmapSession, SUBMISSION_CAPABILITY, extract_host,
        validate_server_url, validate_session_url,
    };

    /// Tiny loopback HTTP/1.1 mock JMAP server that enforces `using` capabilities
    /// and records every JMAP API request body.
    fn spawn_mock_jmap(
        handler: impl Fn(&Value) -> Value + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<Value>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let recorded: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_bg = Arc::clone(&recorded);
        let base_bg = base_url.clone();

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                while let Ok(n) = stream.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        break;
                    }
                }
                let Some(end) = header_end else {
                    continue;
                };
                let head = String::from_utf8_lossy(&buf[..end]);
                let first_line = head.lines().next().unwrap_or_default();
                let resp_json = if first_line.starts_with("GET ") {
                    json!({
                        "capabilities": {
                            "urn:ietf:params:jmap:core": {
                                "maxSizeUpload": 50_000_000,
                                "maxConcurrentUpload": 4,
                                "maxSizeRequest": 10_000_000,
                                "maxConcurrentRequests": 4,
                                "maxCallsInRequest": 16,
                                "maxObjectsInGet": 500,
                                "maxObjectsInSet": 500,
                                "collationAlgorithms": []
                            },
                            "urn:ietf:params:jmap:mail": {},
                            "urn:ietf:params:jmap:submission": {}
                        },
                        "accounts": {
                            "acc-1": {
                                "name": "me@example.test",
                                "isPersonal": true,
                                "isReadOnly": false,
                                "accountCapabilities": {
                                    "urn:ietf:params:jmap:mail": {},
                                    "urn:ietf:params:jmap:submission": {}
                                }
                            }
                        },
                        "primaryAccounts": {
                            "urn:ietf:params:jmap:mail": "acc-1",
                            "urn:ietf:params:jmap:submission": "acc-1"
                        },
                        "username": "me@example.test",
                        "apiUrl": format!("{base_bg}/jmap/api"),
                        "downloadUrl": format!("{base_bg}/jmap/download/{{accountId}}/{{blobId}}/{{name}}?type={{type}}"),
                        "uploadUrl": format!("{base_bg}/jmap/upload/{{accountId}}/"),
                        "eventSourceUrl": format!("{base_bg}/jmap/events"),
                        "state": "s0"
                    })
                } else {
                    let body: Value =
                        serde_json::from_slice(&buf[end..end + content_len]).unwrap_or(Value::Null);
                    recorded_bg.lock().unwrap().push(body.clone());
                    handler(&body)
                };

                let payload = serde_json::to_vec(&resp_json).unwrap();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });

        (base_url, recorded)
    }

    #[tokio::test]
    async fn identities_save_and_send_draft_use_rfc_submission_capabilities() {
        let draft_sent = Arc::new(Mutex::new(false));
        let draft_sent_bg = Arc::clone(&draft_sent);

        let (base_url, recorded) = spawn_mock_jmap(move |req| {
            let using: Vec<&str> = req["using"]
                .as_array()
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let calls = req["methodCalls"].as_array().unwrap();
            let (method, args, call_id) = (
                calls[0][0].as_str().unwrap(),
                &calls[0][1],
                calls[0][2].as_str().unwrap(),
            );

            match method {
                "Identity/get" => {
                    if !using.contains(&SUBMISSION_CAPABILITY) {
                        return json!({
                            "methodResponses": [["error", { "type": "unknownMethod" }, call_id]],
                            "sessionState": "s0"
                        });
                    }
                    json!({
                        "methodResponses": [[
                            "Identity/get",
                            {
                                "accountId": "acc-1",
                                "state": "i1",
                                "list": [{
                                    "id": "id-1",
                                    "name": "Me",
                                    "email": "me@example.test"
                                }],
                                "notFound": []
                            },
                            call_id
                        ]],
                        "sessionState": "s0"
                    })
                }
                "Email/set" => {
                    let create_id = args["create"]
                        .as_object()
                        .and_then(|m| m.keys().next())
                        .unwrap()
                        .clone();
                    json!({
                        "methodResponses": [[
                            "Email/set",
                            {
                                "accountId": "acc-1",
                                "oldState": "e0",
                                "newState": "e1",
                                "created": {
                                    create_id: {
                                        "id": "draft-1",
                                        "blobId": "b-1",
                                        "threadId": "t-1",
                                        "size": 123
                                    }
                                }
                            },
                            call_id
                        ]],
                        "sessionState": "s0"
                    })
                }
                "Email/get" => {
                    let keywords = if *draft_sent_bg.lock().unwrap() {
                        json!({ "$seen": true })
                    } else {
                        json!({ "$draft": true, "$seen": true })
                    };
                    json!({
                        "methodResponses": [[
                            "Email/get",
                            {
                                "accountId": "acc-1",
                                "state": "e1",
                                "list": [{
                                    "id": "draft-1",
                                    "keywords": keywords
                                }],
                                "notFound": []
                            },
                            call_id
                        ]],
                        "sessionState": "s0"
                    })
                }
                "EmailSubmission/set" => {
                    assert!(using.contains(&SUBMISSION_CAPABILITY));
                    let create_id = args["create"]
                        .as_object()
                        .and_then(|m| m.keys().next())
                        .unwrap()
                        .clone();
                    *draft_sent_bg.lock().unwrap() = true;
                    json!({
                        "methodResponses": [
                            [
                                "EmailSubmission/set",
                                {
                                    "accountId": "acc-1",
                                    "oldState": "sub0",
                                    "newState": "sub1",
                                    "created": {
                                        create_id: {
                                            "id": "sub-1",
                                            "sendAt": "2026-12-08T15:00:00Z"
                                        }
                                    }
                                },
                                call_id
                            ],
                            [
                                "Email/set",
                                {
                                    "accountId": "acc-1",
                                    "oldState": "e1",
                                    "newState": "e2",
                                    "updated": { "draft-1": null }
                                },
                                call_id
                            ]
                        ],
                        "sessionState": "s0"
                    })
                }
                other => panic!("unexpected JMAP method: {other}"),
            }
        });

        let session = JmapSession::connect(&JmapConfig {
            server_url: base_url,
            credentials: JmapCredentials::Bearer {
                token: "test-token".into(),
            },
        })
        .await
        .unwrap();

        let identities = session.identities().await.unwrap();
        assert_eq!(
            identities,
            vec![Identity {
                id: IdentityId("id-1".into()),
                name: "Me".into(),
                email: "me@example.test".into(),
            }]
        );

        let draft = Draft {
            identity: identities[0].clone(),
            to: vec![EmailAddress {
                name: Some("Alice".into()),
                email: "alice@example.test".into(),
            }],
            cc: vec![],
            bcc: vec![],
            subject: "Re: Hello".into(),
            body: "Hi Alice!".into(),
            in_reply_to: Some("m-1@example.test".into()),
            references: vec!["m-0@example.test".into(), "m-1@example.test".into()],
        };
        let drafts_mb = MailboxId("mb-drafts".into());
        let sent_mb = MailboxId("mb-sent".into());

        let draft_id = session.save_draft(&draft, &drafts_mb, None).await.unwrap();
        assert_eq!(draft_id, MessageId("draft-1".into()));

        session
            .send_draft(&draft_id, &identities[0].id, &drafts_mb, &sent_mb)
            .await
            .unwrap();
        // Retrying send_draft after $draft is cleared must be a no-op (no second EmailSubmission/set).
        session
            .send_draft(&draft_id, &identities[0].id, &drafts_mb, &sent_mb)
            .await
            .unwrap();

        let methods: Vec<String> = recorded
            .lock()
            .unwrap()
            .iter()
            .map(|r| r["methodCalls"][0][0].as_str().unwrap().to_string())
            .collect();
        assert_eq!(
            methods,
            vec![
                "Identity/get",
                "Email/set",
                "Email/get",
                "EmailSubmission/set",
                "Email/get",
            ]
        );
    }

    #[test]
    fn validates_jmap_server_url_scheme() {
        assert!(validate_server_url("https://mail.example.com").is_ok());
        assert!(validate_server_url("https://api.fastmail.com/jmap/session").is_ok());
        assert!(validate_server_url("http://localhost:8080").is_ok());
        assert!(validate_server_url("http://127.0.0.1:8080").is_ok());
        assert!(validate_server_url("http://[::1]:8080").is_ok());
        assert!(validate_server_url("http://mail.example.com").is_err());
        assert!(validate_server_url("ftp://mail.example.com").is_err());
        assert!(validate_server_url("https://").is_err());
    }

    #[test]
    fn rejects_url_parser_bypass_tricks() {
        assert!(validate_server_url("http://evil.example?@localhost").is_err());
        assert!(validate_server_url("http://evil.example#@127.0.0.1").is_err());
        assert!(validate_server_url(r"http://evil.example\@localhost").is_err());
        assert_eq!(
            extract_host("http://evil.example?@localhost").as_deref(),
            Some("evil.example")
        );
    }

    #[test]
    fn validates_session_endpoint_urls_against_downgrade() {
        assert!(
            validate_session_url(
                "https://mail.example.com",
                "apiUrl",
                "https://api.example.com/jmap/"
            )
            .is_ok()
        );
        assert!(
            validate_session_url(
                "https://mail.example.com",
                "downloadUrl",
                "https://api.example.com/jmap/download/{accountId}/{blobId}/{name}?type={type}"
            )
            .is_ok()
        );
        assert!(
            validate_session_url(
                "https://mail.example.com",
                "apiUrl",
                "http://mail.example.com/jmap/"
            )
            .is_err()
        );
        assert!(
            validate_session_url(
                "https://mail.example.com",
                "apiUrl",
                "http://localhost:8080/jmap/"
            )
            .is_err()
        );
        assert!(
            validate_session_url(
                "http://localhost:8080",
                "apiUrl",
                "http://127.0.0.1:8080/jmap/"
            )
            .is_ok()
        );
        assert!(
            validate_session_url(
                "http://localhost:8080",
                "apiUrl",
                "http://evil.example/jmap/"
            )
            .is_err()
        );
    }
}
