// SPDX-License-Identifier: MIT

//! Pure construction of reply drafts: recipients, subject, threading headers
//! and a quoted plain-text body.

use std::collections::HashSet;

use jiff::tz::TimeZone;
use vela_core::{Draft, EmailAddress, Identity, KnownAddress, Message, VelaError};

use crate::html;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyKind {
    Reply,
    ReplyAll,
}

/// Build a reply to `original`, sent from the identity it was addressed to
/// (or the first identity). Times in the attribution line use `tz`.
pub fn reply(
    original: &Message,
    kind: ReplyKind,
    identities: &[Identity],
    tz: &TimeZone,
) -> Result<Draft, VelaError> {
    let identity = pick_identity(original, identities)
        .ok_or_else(|| VelaError::Other("this account has no sending identity".into()))?;
    let mine = |addr: &EmailAddress| {
        identities
            .iter()
            .any(|id| id.email.eq_ignore_ascii_case(addr.email.trim()))
    };

    let from_me = original.from.iter().any(&mine);
    let primary: &[EmailAddress] = if from_me {
        &original.to
    } else if !original.reply_to.is_empty() {
        &original.reply_to
    } else {
        &original.from
    };

    let mut seen = HashSet::new();
    let mut take = |addrs: &mut dyn Iterator<Item = &EmailAddress>| -> Vec<EmailAddress> {
        addrs
            .filter(|a| !a.email.trim().is_empty() && !mine(a))
            .filter(|a| seen.insert(a.email.trim().to_lowercase()))
            .cloned()
            .collect()
    };
    let (to, cc) = match kind {
        ReplyKind::Reply => (take(&mut primary.iter()), Vec::new()),
        ReplyKind::ReplyAll => {
            let to = take(&mut primary.iter().chain(&original.to));
            let cc = take(&mut original.cc.iter());
            (to, cc)
        }
    };

    let mut references = original.references.clone();
    if let Some(id) = &original.internet_message_id
        && !references.contains(id)
    {
        references.push(id.clone());
    }

    Ok(Draft {
        identity: identity.clone(),
        to,
        cc,
        bcc: Vec::new(),
        subject: reply_subject(&original.subject),
        body: quoted_body(original, tz),
        in_reply_to: original.internet_message_id.clone(),
        references,
    })
}

fn pick_identity<'a>(original: &Message, identities: &'a [Identity]) -> Option<&'a Identity> {
    original
        .to
        .iter()
        .chain(&original.cc)
        .chain(&original.from)
        .find_map(|addr| {
            identities
                .iter()
                .find(|id| id.email.eq_ignore_ascii_case(addr.email.trim()))
        })
        .or_else(|| identities.first())
}

/// Prefix `Re: ` unless the subject already starts with a reply marker.
pub fn reply_subject(subject: &str) -> String {
    let subject = subject.trim();
    let is_reply = subject
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("re:"));
    if is_reply {
        subject.to_string()
    } else {
        format!("Re: {subject}")
    }
}

fn quoted_body(original: &Message, tz: &TimeZone) -> String {
    let prepared = html::prepare_body(original.text_body.as_deref(), original.html_body.as_deref());
    let mut text = prepared.main_text;
    if let Some(quoted) = prepared.quoted_text {
        text.push('\n');
        text.push_str(&quoted);
    }

    let when = original
        .received_at
        .to_zoned(tz.clone())
        .strftime("%Y-%m-%d %H:%M");
    let who = original
        .from
        .first()
        .map(EmailAddress::display_name)
        .unwrap_or("(unknown sender)");

    let mut body = format!("\n\nOn {when}, {who} wrote:\n");
    for line in text.trim_end().lines() {
        if line.is_empty() {
            body.push_str(">\n");
        } else if line.starts_with('>') {
            body.push('>');
            body.push_str(line);
            body.push('\n');
        } else {
            body.push_str("> ");
            body.push_str(line);
            body.push('\n');
        }
    }
    body
}

const MAX_ADDRESS_SUGGESTIONS: usize = 6;

/// A recipient field: committed addresses plus the text still being typed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecipientField {
    addresses: Vec<EmailAddress>,
    draft: String,
}

impl RecipientField {
    pub fn new(addresses: Vec<EmailAddress>) -> Self {
        Self {
            addresses,
            draft: String::new(),
        }
    }

    pub fn addresses(&self) -> &[EmailAddress] {
        &self.addresses
    }

    pub fn draft(&self) -> &str {
        &self.draft
    }

    /// Replace the typed text; entries finished with `,` or `;` that parse
    /// as addresses become committed addresses.
    pub fn set_draft(&mut self, text: &str) {
        let Some(split_at) = text.rfind([',', ';']) else {
            self.draft = text.to_string();
            return;
        };
        let (finished, rest) = text.split_at(split_at);
        let mut invalid = Vec::new();
        for part in finished.split([',', ';']) {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match parse_address(part) {
                Some(addr) => self.push(addr),
                None => invalid.push(part),
            }
        }
        let rest = rest[1..].trim_start();
        self.draft = if invalid.is_empty() {
            rest.to_string()
        } else {
            let mut kept = invalid.join(", ");
            kept.push_str(", ");
            kept.push_str(rest);
            kept
        };
    }

    /// Commit the typed text (Enter or before sending). Returns the text
    /// back as an error when it is not a valid address list.
    pub fn commit(&mut self) -> Result<(), String> {
        let text = std::mem::take(&mut self.draft);
        self.set_draft(&format!("{text},"));
        if self.draft.trim().trim_end_matches(',').trim().is_empty() {
            self.draft.clear();
            Ok(())
        } else {
            Err(self.draft.trim().trim_end_matches(',').trim().to_string())
        }
    }

    pub fn push(&mut self, addr: EmailAddress) {
        let taken = self
            .addresses
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&addr.email));
        if !taken {
            self.addresses.push(addr);
        }
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.addresses.len() {
            self.addresses.remove(index);
        }
    }

    pub fn remove_last(&mut self) {
        self.addresses.pop();
    }

    /// Move a committed address back into the typed text for editing.
    pub fn edit(&mut self, index: usize) {
        if index < self.addresses.len() {
            let addr = self.addresses.remove(index);
            self.draft = format_address(&addr);
        }
    }

    /// Correspondents matching the typed text by name or address, excluding
    /// those already added.
    pub fn suggestions<'a>(&self, book: &'a [KnownAddress]) -> Vec<&'a KnownAddress> {
        let needle = self.draft.trim().to_lowercase();
        if needle.is_empty() {
            return Vec::new();
        }
        book.iter()
            .filter(|known| {
                !self
                    .addresses
                    .iter()
                    .any(|a| a.email.eq_ignore_ascii_case(&known.address.email))
            })
            .filter(|known| {
                known.address.email.to_lowercase().contains(&needle)
                    || known
                        .address
                        .name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
            })
            .take(MAX_ADDRESS_SUGGESTIONS)
            .collect()
    }

    /// Accept a suggested correspondent in place of the typed text.
    pub fn accept(&mut self, addr: EmailAddress) {
        self.draft.clear();
        self.push(addr);
    }
}

/// Parse `addr@host` or `Name <addr@host>` (name optionally quoted).
pub fn parse_address(text: &str) -> Option<EmailAddress> {
    let text = text.trim();
    let (name, email) = match (text.rfind('<'), text.ends_with('>')) {
        (Some(open), true) => {
            let name = text[..open].trim().trim_matches('"').trim();
            (
                Some(name.to_string()).filter(|n| !n.is_empty()),
                &text[open + 1..text.len() - 1],
            )
        }
        _ => (None, text),
    };
    let email = email.trim();
    let (local, domain) = email.split_once('@')?;
    let valid = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !email.contains(char::is_whitespace)
        && !email.contains(['<', '>', ',', ';']);
    valid.then(|| EmailAddress {
        name,
        email: email.to_string(),
    })
}

/// `Name <addr>` when the address has a display name, else the bare address.
pub fn format_address(addr: &EmailAddress) -> String {
    match addr
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
    {
        Some(name) => format!("{name} <{}>", addr.email),
        None => addr.email.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;
    use vela_core::{IdentityId, MessageId, ThreadId};

    fn addr(name: Option<&str>, email: &str) -> EmailAddress {
        EmailAddress {
            name: name.map(str::to_string),
            email: email.into(),
        }
    }

    fn me() -> Vec<Identity> {
        vec![
            Identity {
                id: IdentityId("i-main".into()),
                name: "Me".into(),
                email: "me@x.test".into(),
            },
            Identity {
                id: IdentityId("i-alias".into()),
                name: "Me (work)".into(),
                email: "me@work.test".into(),
            },
        ]
    }

    fn original() -> Message {
        Message {
            id: MessageId("m-2".into()),
            thread_id: ThreadId("t-1".into()),
            subject: "Quarterly plan".into(),
            from: vec![addr(Some("Alice"), "alice@a.test")],
            to: vec![addr(None, "ME@work.test"), addr(Some("Bob"), "bob@b.test")],
            cc: vec![addr(None, "carol@c.test"), addr(None, "bob@b.test")],
            reply_to: vec![],
            internet_message_id: Some("m-2@a.test".into()),
            references: vec!["m-1@a.test".into()],
            received_at: Timestamp::from_second(1_700_000_000).unwrap(),
            unread: false,
            text_body: Some("Hi,\n\nsee below.\n> earlier".into()),
            html_body: None,
            attachments: vec![],
            has_remote_images: false,
        }
    }

    fn emails(addrs: &[EmailAddress]) -> Vec<&str> {
        addrs.iter().map(|a| a.email.as_str()).collect()
    }

    #[test]
    fn reply_targets_sender_from_addressed_identity_with_threading() {
        let draft = reply(&original(), ReplyKind::Reply, &me(), &TimeZone::UTC).unwrap();
        assert_eq!(draft.identity.id, IdentityId("i-alias".into()));
        assert_eq!(emails(&draft.to), ["alice@a.test"]);
        assert!(draft.cc.is_empty());
        assert_eq!(draft.subject, "Re: Quarterly plan");
        assert_eq!(draft.in_reply_to.as_deref(), Some("m-2@a.test"));
        assert_eq!(draft.references, ["m-1@a.test", "m-2@a.test"]);
        assert_eq!(
            draft.body,
            "\n\nOn 2023-11-14 22:13, Alice wrote:\n> Hi,\n>\n> see below.\n>> earlier\n"
        );
    }

    #[test]
    fn reply_all_excludes_own_addresses_and_dedupes() {
        let draft = reply(&original(), ReplyKind::ReplyAll, &me(), &TimeZone::UTC).unwrap();
        assert_eq!(emails(&draft.to), ["alice@a.test", "bob@b.test"]);
        assert_eq!(emails(&draft.cc), ["carol@c.test"]);
    }

    #[test]
    fn reply_prefers_reply_to_and_own_message_goes_to_its_recipients() {
        let mut msg = original();
        msg.reply_to = vec![addr(None, "list@a.test")];
        let draft = reply(&msg, ReplyKind::Reply, &me(), &TimeZone::UTC).unwrap();
        assert_eq!(emails(&draft.to), ["list@a.test"]);

        msg.from = vec![addr(None, "me@x.test")];
        let draft = reply(&msg, ReplyKind::Reply, &me(), &TimeZone::UTC).unwrap();
        assert_eq!(emails(&draft.to), ["bob@b.test"]);
    }

    #[test]
    fn reply_without_identity_fails() {
        assert!(reply(&original(), ReplyKind::Reply, &[], &TimeZone::UTC).is_err());
    }

    #[test]
    fn parses_bare_and_named_addresses() {
        assert_eq!(
            parse_address(" bob@b.test "),
            Some(addr(None, "bob@b.test"))
        );
        assert_eq!(
            parse_address("\"Bob B\" <bob@b.test>"),
            Some(addr(Some("Bob B"), "bob@b.test"))
        );
        assert_eq!(
            parse_address("<bob@b.test>"),
            Some(addr(None, "bob@b.test"))
        );
        for bad in ["bob", "@b.test", "bob@", "bob b@b.test", "a@b@c"] {
            assert_eq!(parse_address(bad), None, "{bad}");
        }
    }

    #[test]
    fn recipient_field_commits_finished_entries_and_keeps_invalid_text() {
        let mut field = RecipientField::new(vec![addr(None, "alice@a.test")]);
        field.set_draft("Bob <bob@b.test>, ALICE@a.test; car");
        assert_eq!(emails(field.addresses()), ["alice@a.test", "bob@b.test"]);
        assert_eq!(field.draft(), "car");

        field.set_draft("nope, dan@d.test,");
        assert_eq!(field.draft(), "nope, ");
        assert_eq!(field.commit(), Err("nope".into()));

        field.set_draft("carol@c.test");
        assert_eq!(field.commit(), Ok(()));
        assert_eq!(
            emails(field.addresses()),
            ["alice@a.test", "bob@b.test", "dan@d.test", "carol@c.test"]
        );
        assert_eq!(field.draft(), "");

        field.edit(1);
        assert_eq!(field.draft(), "Bob <bob@b.test>");
        assert_eq!(field.addresses().len(), 3);
    }

    #[test]
    fn recipient_suggestions_match_name_or_address_and_skip_added() {
        let book = KnownAddress::tally([(
            &[addr(Some("Bobby Tables"), "bob@b.test")][..],
            &[addr(None, "alice@a.test"), addr(None, "rob@r.test")][..],
        )]);
        let mut field = RecipientField::new(vec![addr(None, "alice@a.test")]);
        field.set_draft("b");
        let found: Vec<&str> = field
            .suggestions(&book)
            .iter()
            .map(|k| k.address.email.as_str())
            .collect();
        assert_eq!(found, ["bob@b.test", "rob@r.test"]);
        field.set_draft("tables");
        assert_eq!(field.suggestions(&book).len(), 1);
        field.set_draft("alice");
        assert!(field.suggestions(&book).is_empty());
    }

    #[test]
    fn subject_keeps_existing_reply_prefix() {
        assert_eq!(reply_subject("RE: hello"), "RE: hello");
        assert_eq!(reply_subject("re:hello"), "re:hello");
        assert_eq!(reply_subject("Ремонт"), "Re: Ремонт");
        assert_eq!(reply_subject("  "), "Re: ");
    }
}
