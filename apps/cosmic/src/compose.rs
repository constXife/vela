// SPDX-License-Identifier: MIT

//! Reply compose window: form state, its messages and its view.
//!
//! The window owns only UI state. Anything touching the network is returned
//! to the app as an [`Outcome`], so `main.rs` stays the single place that
//! talks to the JMAP session.

use cosmic::iced::widget::text_editor::{Binding, KeyPress};
use cosmic::iced::{Alignment, Length, window};
use cosmic::iced::{keyboard, keyboard::key};
use cosmic::{Element, widget};
use vela_core::{Draft, Identity, KnownAddress, MessageId};
use vela_flows::compose::{RecipientField, format_address};

use crate::{Message, muted_text_style};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    To,
    Cc,
}

#[derive(Clone, Debug)]
pub enum RecipientMsg {
    Draft(String),
    Submit,
    Edit(usize),
    Remove(usize),
    RemoveLast,
    Accept(usize),
    Highlight(Option<usize>),
    Dismiss,
}

#[derive(Clone, Debug)]
pub enum ComposeMsg {
    Identity(usize),
    Recipients(Field, RecipientMsg),
    Subject(String),
    Body(widget::text_editor::Action),
    Send,
    /// Result of saving and submitting; `saved` is the draft stored on the
    /// server, kept so a retry replaces it instead of piling up copies.
    Sent {
        saved: Option<MessageId>,
        result: Result<(), String>,
    },
    Discard,
    Close,
    Drag,
    Maximize,
    Minimize,
}

/// How the draft being sent relates to the copy stored on the server.
pub enum Stored {
    /// Nothing stored yet: save it first.
    New,
    /// Edited since it was stored: save a new copy replacing this one.
    Replace(MessageId),
    /// Stored exactly as shown (a retry): submit it without saving again.
    Unchanged(MessageId),
}

/// What the app must do after a compose message.
pub enum Outcome {
    None,
    Send {
        draft: Draft,
        stored: Stored,
    },
    /// Close the window, saving the draft first when there is one to keep.
    Close {
        save: Option<(Draft, Option<MessageId>)>,
    },
    /// Close the window and delete the stored draft, if any.
    Discard(Option<MessageId>),
    Sent,
    Drag,
    Maximize,
    Minimize,
}

pub struct ComposeWindow {
    pub session_gen: u64,
    identities: Vec<Identity>,
    identity_labels: Vec<String>,
    identity: usize,
    to: RecipientField,
    cc: RecipientField,
    subject: String,
    body: widget::text_editor::Content,
    in_reply_to: Option<String>,
    references: Vec<String>,
    address_book: Vec<KnownAddress>,
    suggest_field: Option<Field>,
    suggest_highlight: Option<usize>,
    draft_id: Option<MessageId>,
    sending: bool,
    /// Edited since opening or since the last copy stored on the server.
    dirty: bool,
    error: Option<String>,
}

impl ComposeWindow {
    pub fn new(
        session_gen: u64,
        draft: Draft,
        identities: Vec<Identity>,
        address_book: Vec<KnownAddress>,
    ) -> Self {
        let identity = identities
            .iter()
            .position(|i| i.id == draft.identity.id)
            .unwrap_or(0);
        let identity_labels = identities
            .iter()
            .map(|i| format_address(&i.address()))
            .collect();
        Self {
            session_gen,
            identities,
            identity_labels,
            identity,
            to: RecipientField::new(draft.to),
            cc: RecipientField::new(draft.cc),
            subject: draft.subject,
            body: widget::text_editor::Content::with_text(&draft.body),
            in_reply_to: draft.in_reply_to,
            references: draft.references,
            address_book,
            suggest_field: None,
            suggest_highlight: None,
            draft_id: None,
            sending: false,
            dirty: false,
            error: None,
        }
    }

    pub fn title(&self) -> &str {
        &self.subject
    }

    fn field_mut(&mut self, field: Field) -> &mut RecipientField {
        match field {
            Field::To => &mut self.to,
            Field::Cc => &mut self.cc,
        }
    }

    fn field(&self, field: Field) -> &RecipientField {
        match field {
            Field::To => &self.to,
            Field::Cc => &self.cc,
        }
    }

    fn suggestions(&self, field: Field) -> Vec<&KnownAddress> {
        if self.suggest_field == Some(field) {
            self.field(field).suggestions(&self.address_book)
        } else {
            Vec::new()
        }
    }

    /// The draft as typed, with committed recipients only.
    fn draft(&self) -> Draft {
        Draft {
            identity: self.identities[self.identity].clone(),
            to: self.to.addresses().to_vec(),
            cc: self.cc.addresses().to_vec(),
            bcc: Vec::new(),
            subject: self.subject.clone(),
            body: self.body.text(),
            in_reply_to: self.in_reply_to.clone(),
            references: self.references.clone(),
        }
    }

    pub fn update(&mut self, msg: ComposeMsg) -> Outcome {
        match msg {
            ComposeMsg::Identity(index) => {
                if index < self.identities.len() {
                    self.identity = index;
                    self.dirty = true;
                }
                Outcome::None
            }
            ComposeMsg::Recipients(field, msg) => {
                self.update_recipients(field, msg);
                Outcome::None
            }
            ComposeMsg::Subject(subject) => {
                self.subject = subject;
                self.dirty = true;
                Outcome::None
            }
            ComposeMsg::Body(action) => {
                self.dirty |= action.is_edit();
                self.body.perform(action);
                Outcome::None
            }
            ComposeMsg::Send => {
                if self.sending {
                    return Outcome::None;
                }
                for field in [Field::To, Field::Cc] {
                    if let Err(bad) = self.field_mut(field).commit() {
                        self.error = Some(format!("Not a valid address: {bad}"));
                        return Outcome::None;
                    }
                }
                if self.to.addresses().is_empty() && self.cc.addresses().is_empty() {
                    self.error = Some("Add at least one recipient.".into());
                    return Outcome::None;
                }
                self.error = None;
                self.sending = true;
                let stored = match (&self.draft_id, self.dirty) {
                    (None, _) => Stored::New,
                    (Some(id), true) => Stored::Replace(id.clone()),
                    (Some(id), false) => Stored::Unchanged(id.clone()),
                };
                Outcome::Send {
                    draft: self.draft(),
                    stored,
                }
            }
            ComposeMsg::Sent { saved, result } => {
                self.sending = false;
                if saved.is_some() {
                    self.draft_id = saved;
                    self.dirty = false;
                }
                match result {
                    Ok(()) => Outcome::Sent,
                    Err(err) => {
                        self.error = Some(err);
                        Outcome::None
                    }
                }
            }
            ComposeMsg::Discard => Outcome::Discard(self.draft_id.clone()),
            ComposeMsg::Close => Outcome::Close {
                save: self.dirty.then(|| (self.draft(), self.draft_id.clone())),
            },
            ComposeMsg::Drag => Outcome::Drag,
            ComposeMsg::Maximize => Outcome::Maximize,
            ComposeMsg::Minimize => Outcome::Minimize,
        }
    }

    fn update_recipients(&mut self, field: Field, msg: RecipientMsg) {
        match msg {
            RecipientMsg::Draft(text) => {
                self.field_mut(field).set_draft(&text);
                self.suggest_field = Some(field);
                self.suggest_highlight = None;
                self.dirty = true;
            }
            RecipientMsg::Submit => {
                match self.field_mut(field).commit() {
                    Ok(()) => self.error = None,
                    Err(bad) => self.error = Some(format!("Not a valid address: {bad}")),
                }
                self.suggest_field = None;
                self.dirty = true;
            }
            RecipientMsg::Edit(index) => {
                self.field_mut(field).edit(index);
                self.dirty = true;
            }
            RecipientMsg::Remove(index) => {
                self.field_mut(field).remove(index);
                self.dirty = true;
            }
            RecipientMsg::RemoveLast => {
                self.field_mut(field).remove_last();
                self.dirty = true;
            }
            RecipientMsg::Accept(index) => {
                if let Some(known) = self.suggestions(field).get(index) {
                    let addr = known.address.clone();
                    self.field_mut(field).accept(addr);
                    self.dirty = true;
                }
                self.suggest_field = None;
                self.suggest_highlight = None;
            }
            RecipientMsg::Highlight(index) => self.suggest_highlight = index,
            RecipientMsg::Dismiss => {
                self.suggest_field = None;
                self.suggest_highlight = None;
            }
        }
    }

    pub fn view(&self, win: window::Id) -> Element<'_, Message> {
        let wrap = move |msg: ComposeMsg| Message::Compose(win, msg);
        let header = widget::header_bar()
            .title(format!(
                "Reply: {}",
                vela_flows::html::clean_snippet(&self.subject, 48)
            ))
            .on_drag(wrap(ComposeMsg::Drag))
            .on_double_click(wrap(ComposeMsg::Maximize))
            .on_minimize(wrap(ComposeMsg::Minimize))
            .on_maximize(wrap(ComposeMsg::Maximize))
            .on_close(wrap(ComposeMsg::Close));

        let label = |text: &'static str| {
            widget::container(
                widget::text::body(text).class(cosmic::theme::Text::Custom(muted_text_style)),
            )
            .width(Length::Fixed(64.0))
        };
        let from: Element<'_, Message> = if self.identities.len() > 1 {
            widget::dropdown(&self.identity_labels, Some(self.identity), move |i| {
                Message::Compose(win, ComposeMsg::Identity(i))
            })
            .into()
        } else {
            widget::text::body(self.identity_labels[self.identity].clone()).into()
        };

        let subject = widget::text_input("Subject", &self.subject)
            .on_input(move |s| Message::Compose(win, ComposeMsg::Subject(s)))
            .width(Length::Fill);

        let body = widget::text_editor::text_editor(&self.body)
            .placeholder("Write your reply…")
            .padding(8)
            .size(14.0)
            .height(Length::Fill)
            .wrapping(cosmic::iced::widget::text::Wrapping::WordOrGlyph)
            .key_binding(move |press: KeyPress| send_binding(win, press))
            .on_action(move |action| Message::Compose(win, ComposeMsg::Body(action)));

        let mut actions = widget::row::with_capacity(4)
            .spacing(8)
            .align_y(Alignment::Center);
        if let Some(err) = &self.error {
            actions =
                actions.push(widget::text::body(err.clone()).class(cosmic::theme::Text::Accent));
        }
        actions = actions
            .push(widget::space::horizontal())
            .push(
                widget::button::standard("Discard")
                    .on_press_maybe((!self.sending).then(|| wrap(ComposeMsg::Discard))),
            )
            .push(
                widget::button::suggested(if self.sending { "Sending…" } else { "Send" })
                    .leading_icon(widget::icon::from_name("mail-send-symbolic").handle())
                    .on_press_maybe((!self.sending).then(|| wrap(ComposeMsg::Send))),
            );

        let form = widget::column::with_capacity(6)
            .spacing(10)
            .padding([12, 20, 16, 20])
            .push(
                widget::row::with_capacity(2)
                    .push(label("From"))
                    .push(from)
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(label("To"))
                    .push(self.recipient_input(win, Field::To))
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(label("Cc"))
                    .push(self.recipient_input(win, Field::Cc))
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(
                widget::row::with_capacity(2)
                    .push(label("Subject"))
                    .push(subject)
                    .spacing(8)
                    .align_y(Alignment::Center),
            )
            .push(body)
            .push(actions)
            .height(Length::Fill);

        widget::container(
            widget::column::with_capacity(3)
                .push(header)
                .push(widget::divider::horizontal::default())
                .push(form)
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .width(Length::Fill)
        .height(Length::Fill)
        .class(cosmic::theme::Container::Background)
        .into()
    }

    fn recipient_input(&self, win: window::Id, field: Field) -> Element<'_, Message> {
        let wrap =
            move |msg: RecipientMsg| Message::Compose(win, ComposeMsg::Recipients(field, msg));
        let recipients = self.field(field);
        let tokens = recipients
            .addresses()
            .iter()
            .map(|addr| crate::widgets::Token {
                label: format_address(addr),
                warning: false,
            })
            .collect();
        let suggestions = self
            .suggestions(field)
            .into_iter()
            .map(|known| crate::widgets::SuggestionItem {
                label: known.address.display_name().to_string(),
                detail: Some(known.address.email.clone()),
            })
            .collect();
        let highlight = if self.suggest_field == Some(field) {
            self.suggest_highlight
        } else {
            None
        };
        crate::widgets::token_input(
            recipient_input_id(win, field),
            "",
            recipients.draft(),
            tokens,
        )
        .on_input(move |text| wrap(RecipientMsg::Draft(text)))
        .on_submit(move |_| wrap(RecipientMsg::Submit))
        .on_edit_token(move |i| wrap(RecipientMsg::Edit(i)))
        .on_remove_token(move |i| wrap(RecipientMsg::Remove(i)))
        .on_remove_last(wrap(RecipientMsg::RemoveLast))
        .suggestions(
            suggestions,
            highlight,
            420.0,
            move |i| wrap(RecipientMsg::Accept(i)),
            move |i| wrap(RecipientMsg::Highlight(i)),
            wrap(RecipientMsg::Dismiss),
        )
        .into()
    }
}

fn recipient_input_id(win: window::Id, field: Field) -> widget::Id {
    widget::Id::new(format!("vela-compose-{win:?}-{field:?}"))
}

/// Ctrl+Enter in the body sends; every other key keeps its default binding.
fn send_binding(win: window::Id, press: KeyPress) -> Option<Binding<Message>> {
    if press.modifiers.control() && matches!(press.key, keyboard::Key::Named(key::Named::Enter)) {
        return Some(Binding::Custom(Message::Compose(win, ComposeMsg::Send)));
    }
    Binding::from_key_press(press)
}
