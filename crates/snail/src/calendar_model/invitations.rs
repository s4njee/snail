//! Invitations by mail (backlogv2 S8.4, RFC 6047). Google and some CalDAV servers write to the
//! guests themselves. For every other calendar Snail does: guests are invited, told about changes
//! and called off, and an answer goes to the organizer, from the user's own mail account.

use anyhow::{Context, Result, bail};
use chrono::TimeZone;
use chrono_tz::Tz;

use snail_core::calendar::{
    CalendarAttendee, CalendarEvent, CalendarWrite, EventEditScope, ScopedEventMutation,
    edited_part,
};
use snail_core::compose::{Attachment, CalendarPart, Draft};
use snail_core::ical::{
    Invitation, InvitationMethod, answer_invitation, caldav_occurrence, expand_event_between,
    invitation_for_guests, organizer, parse_calendar_file, parse_event_resource,
    serialize_attendee_reply, serialize_event, with_organizer, with_timezones,
};
use snail_core::mime::Recipient;
use snail_core::store::{CalendarRow, EventRow, LOCAL_PROVIDER};
use snail_ui::words::tr;
use snail_ui::{tr, words};

use super::standalone::attendee_rows;
use super::{CalendarModel, EventDraft, original_timestamp};
use crate::mail_model::FromAddress;

/// Whether an edit has to be told to others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Told {
    /// By mail, unless the calendar's server does it.
    Mail,
    /// The caller sees to it, or it came from the others.
    Elsewhere,
}

/// How the guests of an event in a calendar hear about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuestMail {
    Server,
    From(String),
    /// No mail account can send.
    Nobody,
}

/// What came of answering an invitation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
    /// The calendar the event is in now.
    pub calendar: Option<String>,
}

/// What a calendar message means here, for the card above it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InvitationView {
    /// The invited address of the user, when they are a guest.
    pub me: Option<String>,
    /// The user's answer so far.
    pub answer: Option<String>,
    /// The event in one of the user's calendars, and the start of the occurrence meant.
    pub event: Option<(i64, i64)>,
    /// That event can be removed.
    pub removable: bool,
    /// The sender of an answer is the guest it speaks for.
    pub trusted: bool,
}

/// An edit of an event, seen as its guests see it.
pub(super) struct GuestChange<'a> {
    pub calendar: &'a CalendarRow,
    /// The part that was edited, as it was. `None` for a new event.
    pub before: Option<&'a CalendarEvent>,
    pub after: &'a CalendarEvent,
    pub scope: EventEditScope,
    /// What was stored.
    pub mutation: &'a mut ScopedEventMutation,
}

fn same_address(one: &str, other: &str) -> bool {
    one.trim().eq_ignore_ascii_case(other.trim())
}

fn filled(text: Option<&String>) -> Option<&str> {
    text.map(|text| text.trim()).filter(|text| !text.is_empty())
}

/// What guests are asked to come to; a change in their answers alone is no news to them.
fn differs(before: &CalendarEvent, after: &CalendarEvent, scope: EventEditScope) -> bool {
    filled(before.summary.as_ref()) != filled(after.summary.as_ref())
        || filled(before.location.as_ref()) != filled(after.location.as_ref())
        || filled(before.description.as_ref()) != filled(after.description.as_ref())
        || before.start_utc != after.start_utc
        || before.end_utc != after.end_utc
        || before.all_day != after.all_day
        || (scope != EventEditScope::This && before.rrule != after.rrule)
}

/// Nobody needs mail about what is over.
fn is_ahead(event: &CalendarEvent, now: i64) -> bool {
    const YEAR: i64 = 366 * 86_400;
    if event.rrule.is_none() && event.rdate.is_none() {
        return event.end_utc.is_some_and(|end| end > now);
    }
    expand_event_between(event, now, now.saturating_add(YEAR)).map_or(true, |list| !list.is_empty())
}

fn day_and_time(event: &CalendarEvent) -> String {
    let zone: Tz = event
        .tz
        .as_deref()
        .and_then(|zone| zone.parse().ok())
        .unwrap_or(chrono_tz::UTC);
    let Some(start) = event.start_utc else {
        return tr("Time not supplied").into();
    };
    if event.all_day {
        return chrono_tz::UTC
            .timestamp_opt(start, 0)
            .single()
            .map(|day| words::date(&day, "%a, %b %-d, %Y"))
            .unwrap_or_default();
    }
    let at = |time: i64| zone.timestamp_opt(time, 0).single();
    let begins = at(start)
        .map(|time| words::date(&time, "%a, %b %-d, %Y, %H:%M"))
        .unwrap_or_default();
    let ends = event
        .end_utc
        .and_then(at)
        .map(|time| time.format("%H:%M").to_string())
        .unwrap_or_default();
    format!("{begins}–{ends} ({})", zone.name())
}

impl CalendarModel {
    fn mail_addresses(&self) -> Vec<FromAddress> {
        self.mail
            .as_ref()
            .map(|mail| mail.from_addresses())
            .unwrap_or_default()
    }

    /// Addresses that mean the user: those mail can be sent from, and those of the accounts.
    fn own_addresses(&self) -> Vec<String> {
        self.mail_addresses()
            .into_iter()
            .map(|from| from.address)
            .chain(
                self.store
                    .accounts()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|account| account.address),
            )
            .collect()
    }

    /// Who invites for a calendar: its account if it can send mail, else the default address.
    fn host(&self, calendar: &CalendarRow) -> Option<FromAddress> {
        let addresses = self.mail_addresses();
        let account = self
            .store
            .accounts()
            .ok()?
            .into_iter()
            .find(|account| account.id == calendar.account_id);
        account
            .as_ref()
            .and_then(|account| {
                addresses
                    .iter()
                    .find(|from| same_address(&from.address, &account.address))
            })
            .or_else(|| {
                addresses
                    .iter()
                    .find(|from| from.account == calendar.account_id)
            })
            .or_else(|| {
                // A server that invites guests itself wants the address it knows.
                (!calendar.info.supports_scheduling)
                    .then(|| addresses.first())
                    .flatten()
            })
            .cloned()
            .or_else(|| {
                account
                    .filter(|account| {
                        calendar.info.supports_scheduling && account.address.contains('@')
                    })
                    .map(|account| FromAddress {
                        account: account.id,
                        address: account.address,
                        name: None,
                        reply_to: None,
                    })
            })
    }

    /// For the event editor: who will write to the guests.
    pub(super) fn guest_mail(&self, calendar: &CalendarRow) -> GuestMail {
        if calendar.info.supports_scheduling {
            return GuestMail::Server;
        }
        match self.host(calendar) {
            Some(from) => GuestMail::From(from.address),
            None => GuestMail::Nobody,
        }
    }

    /// Say in the text of an event with guests who invites them, and on a CalDAV server also
    /// what its time zones mean.
    pub(super) fn name_organizer(
        &self,
        calendar: &CalendarRow,
        event: &mut CalendarEvent,
    ) -> Result<()> {
        if calendar.provider == "google" {
            return Ok(());
        }
        let Some(mut text) = event.raw_ical.take() else {
            return Ok(());
        };
        if !event.attendees.is_empty()
            && organizer(&text).is_none()
            && let Some(host) = self.host(calendar)
        {
            text = with_organizer(&text, (&host.address, host.name.as_deref()))?;
        }
        if calendar.provider == "caldav" {
            text = with_timezones(&text)?;
        }
        event.raw_ical = Some(text);
        Ok(())
    }

    /// Write to the guests, or to the organizer when the user is a guest. The event is already
    /// saved, so a mail that cannot be queued does not undo it.
    pub(super) fn tell_guests(&self, change: GuestChange, now: i64) {
        if change.calendar.info.supports_scheduling || change.calendar.provider == "google" {
            return;
        }
        if let Err(error) = self.write_to_guests(change, now) {
            log::warn!("could not write to the guests of an event: {error:#}");
        }
    }

    fn write_to_guests(&self, change: GuestChange, now: i64) -> Result<()> {
        let GuestChange {
            calendar,
            before,
            after,
            scope,
            mutation,
        } = change;
        let Some(host) = self.host(calendar) else {
            return Ok(());
        };
        let own = self.own_addresses();
        let is_own = |address: &str| own.iter().any(|mine| same_address(mine, address));
        let shortened = mutation
            .successor
            .is_some()
            .then(|| mutation.master.clone())
            .flatten();
        let in_series = mutation.exception.is_none();
        let Some(stored) = edited_part(mutation) else {
            return Ok(());
        };
        let text = stored.raw_ical.clone().unwrap_or_default();
        let from = match organizer(&text) {
            Some((address, _)) if !is_own(&address) => {
                // Somebody else's meeting: only the user's own answer goes out.
                let answer = |event: &CalendarEvent| {
                    event
                        .attendees
                        .iter()
                        .find(|guest| guest.is_self || is_own(&guest.email))
                        .map(|guest| (guest.email.clone(), guest.status.clone()))
                };
                if let Some((me, status)) = answer(after)
                    && before
                        .and_then(answer)
                        .is_some_and(|(_, old)| old != status)
                    && matches!(&*status, "accepted" | "tentative" | "declined")
                {
                    let one = match before.filter(|_| scope == EventEditScope::This) {
                        // Only this occurrence of the series is answered.
                        Some(before) if before.recurring_event_id.is_none() => {
                            let at = self.nominal_start(before)?;
                            let text = invitation_for_guests(
                                stored,
                                InvitationMethod::Request,
                                (&address, None),
                                Some(at),
                            )?;
                            parse_event_resource("", None, &text)?
                        }
                        _ => stored.clone(),
                    };
                    self.mail_answer(&one, &me, &status, &address)?;
                }
                return Ok(());
            }
            Some((address, _)) => self
                .mail_addresses()
                .into_iter()
                .find(|from| same_address(&from.address, &address))
                .unwrap_or(host),
            None => host,
        };
        let guests = |event: &CalendarEvent| -> Vec<CalendarAttendee> {
            event
                .attendees
                .iter()
                .filter(|guest| !guest.is_self && !is_own(&guest.email))
                .cloned()
                .collect()
        };
        let invited = guests(after);
        let known = before.map(guests).unwrap_or_default();
        let listed = |list: &[CalendarAttendee], guest: &CalendarAttendee| {
            list.iter()
                .any(|other| same_address(&other.email, &guest.email))
        };
        let removed: Vec<_> = known
            .iter()
            .filter(|guest| !listed(&invited, guest))
            .cloned()
            .collect();
        let added: Vec<_> = invited
            .iter()
            .filter(|guest| !listed(&known, guest))
            .cloned()
            .collect();
        let only = match before {
            Some(before)
                if scope == EventEditScope::This && in_series && stored.rrule.is_some()
                    || stored.rdate.is_some() && scope == EventEditScope::This =>
            {
                Some(self.nominal_start(before)?)
            }
            _ => None,
        };
        let ahead = |event: &CalendarEvent| match scope {
            EventEditScope::This => event.end_utc.is_some_and(|end| end > now),
            _ => is_ahead(event, now),
        };
        if let Some(before) = before
            && !removed.is_empty()
            && ahead(before)
        {
            let mut gone = stored.clone();
            gone.attendees.clone_from(&removed);
            // The text names only who is left; the removed are named again to be told.
            gone.raw_ical = Some(match &before.raw_ical {
                Some(text) if organizer(text).is_some() => text.clone(),
                _ => serialize_event(before)?,
            });
            self.mail_event(
                &from,
                &removed,
                InvitationMethod::Cancel,
                &gone,
                before,
                only,
                false,
            )?;
        }
        let changed = before.is_none_or(|before| differs(before, after, scope));
        let to = if changed { &invited } else { &added };
        if to.is_empty() || !ahead(after) {
            return Ok(());
        }
        self.mail_event(
            &from,
            to,
            InvitationMethod::Request,
            stored,
            after,
            only,
            changed && added.len() < invited.len(),
        )?;
        if let Some(shortened) = shortened
            && !known.is_empty()
            && is_ahead(&shortened, now)
        {
            self.mail_event(
                &from,
                &known,
                InvitationMethod::Request,
                &shortened,
                &shortened,
                None,
                true,
            )?;
        }
        Ok(())
    }

    /// The start an occurrence has by the rule of its series.
    fn nominal_start(&self, occurrence: &CalendarEvent) -> Result<i64> {
        occurrence
            .original_start
            .as_deref()
            .and_then(original_timestamp)
            .or(occurrence.start_utc)
            .context("The event has no start.")
    }

    pub(super) fn tell_guests_of_removal(
        &self,
        calendar: &CalendarRow,
        event: &CalendarEvent,
        occurrence: i64,
        scope: EventEditScope,
        now: i64,
    ) {
        if calendar.info.supports_scheduling || calendar.provider == "google" {
            return;
        }
        let tell = || -> Result<()> {
            let Some(mut host) = self.host(calendar) else {
                return Ok(());
            };
            let own = self.own_addresses();
            let is_own = |address: &str| own.iter().any(|mine| same_address(mine, address));
            if let Some((address, _)) = event.raw_ical.as_deref().and_then(organizer) {
                if !is_own(&address) {
                    return Ok(());
                }
                let named = self
                    .mail_addresses()
                    .into_iter()
                    .find(|from| same_address(&from.address, &address));
                host = named.unwrap_or(host);
            }
            let recurring = event.rrule.is_some() || event.rdate.is_some();
            let scope = if recurring {
                scope
            } else {
                EventEditScope::All
            };
            let part = super::opened_part(event, occurrence, scope)?;
            let guests: Vec<_> = part
                .attendees
                .iter()
                .filter(|guest| !guest.is_self && !is_own(&guest.email))
                .cloned()
                .collect();
            if guests.is_empty() {
                return Ok(());
            }
            match scope {
                EventEditScope::All => {
                    if is_ahead(event, now) {
                        let method = InvitationMethod::Cancel;
                        self.mail_event(&host, &guests, method, event, &part, None, false)?;
                    }
                }
                EventEditScope::This => {
                    if part.end_utc.is_some_and(|end| end > now) {
                        let only = Some(self.nominal_start(&part)?);
                        let method = InvitationMethod::Cancel;
                        self.mail_event(&host, &guests, method, event, &part, only, false)?;
                    }
                }
                EventEditScope::ThisAndFuture => {
                    if part.end_utc.is_none_or(|end| end <= now) && !is_ahead(event, now) {
                        return Ok(());
                    }
                    let left = snail_core::ical::caldav_event_removal(event, occurrence, scope)?;
                    let method = InvitationMethod::Request;
                    self.mail_event(&host, &guests, method, &left, &left, None, true)?;
                }
            }
            Ok(())
        };
        if let Err(error) = tell() {
            log::warn!("could not call off an event: {error:#}");
        }
    }

    /// `shown` is what the text of the mail says; `event` is what its calendar part is made of.
    #[allow(clippy::too_many_arguments)]
    fn mail_event(
        &self,
        from: &FromAddress,
        to: &[CalendarAttendee],
        method: InvitationMethod,
        event: &CalendarEvent,
        shown: &CalendarEvent,
        only: Option<i64>,
        update: bool,
    ) -> Result<()> {
        let mut event = event.clone();
        if method == InvitationMethod::Cancel {
            event.attendees = to.to_vec();
        }
        let ics =
            invitation_for_guests(&event, method, (&from.address, from.name.as_deref()), only)?;
        let title = filled(shown.summary.as_ref())
            .unwrap_or_else(|| tr("Untitled event"))
            .to_string();
        let subject = match method {
            InvitationMethod::Cancel => tr!("Cancelled: {title}", title = title),
            _ if update => tr!("Updated invitation: {title}", title = title),
            _ => tr!("Invitation: {title}", title = title),
        };
        let mut body = vec![title, day_and_time(shown)];
        body.extend(filled(shown.location.as_ref()).map(str::to_string));
        if method != InvitationMethod::Cancel
            && let Some(notes) = filled(shown.description.as_ref())
        {
            body.push(String::new());
            body.push(notes.to_string());
        }
        let attachments = if method == InvitationMethod::Request {
            vec![Attachment {
                filename: "invite.ics".into(),
                content_type: "application/ics".into(),
                bytes: ics.clone().into_bytes(),
            }]
        } else {
            Vec::new()
        };
        self.mail_calendar(
            from,
            to.iter()
                .map(|guest| Recipient {
                    name: guest.display_name.clone(),
                    address: guest.email.clone(),
                })
                .collect(),
            subject,
            body.join("\n"),
            CalendarPart {
                method: if method == InvitationMethod::Cancel {
                    "CANCEL"
                } else {
                    "REQUEST"
                },
                ics,
            },
            attachments,
        )
    }

    fn mail_answer(
        &self,
        event: &CalendarEvent,
        me: &str,
        status: &str,
        organizer: &str,
    ) -> Result<()> {
        let from = self
            .mail_addresses()
            .into_iter()
            .find(|from| same_address(&from.address, me))
            .with_context(|| {
                tr!(
                    "{address} was invited, and no mail account here sends from that address.",
                    address = me
                )
            })?;
        let ics = serialize_attendee_reply(event, me, status, organizer)?;
        let title = filled(event.summary.as_ref()).unwrap_or_else(|| tr("Untitled event"));
        let subject = match status {
            "accepted" => tr!("Accepted: {title}", title = title),
            "tentative" => tr!("Maybe: {title}", title = title),
            _ => tr!("Declined: {title}", title = title),
        };
        let body = format!("{subject}\n{}", day_and_time(event));
        self.mail_calendar(
            &from,
            vec![Recipient {
                name: None,
                address: organizer.into(),
            }],
            subject,
            body,
            CalendarPart {
                method: "REPLY",
                ics,
            },
            Vec::new(),
        )
    }

    fn mail_calendar(
        &self,
        from: &FromAddress,
        to: Vec<Recipient>,
        subject: String,
        body_text: String,
        calendar: CalendarPart,
        attachments: Vec<Attachment>,
    ) -> Result<()> {
        let mail = self.mail.as_ref().context("No sending account.")?;
        let raw = snail_core::compose::build_raw(&Draft {
            from_name: from.name.clone(),
            from_addr: Some(from.address.clone()),
            reply_to: from.reply_to.clone(),
            to,
            subject,
            body_text,
            attachments,
            calendar: Some(calendar),
            ..Default::default()
        })?;
        mail.enqueue_send_for(&raw, from.account)
            .context("The mail could not be queued.")?;
        Ok(())
    }

    /// The user's calendar entry for an invitation: the calendar, the row, and the start of the
    /// occurrence meant as it is shown now.
    fn invited_event(
        &self,
        invite: &Invitation,
        me: Option<&str>,
    ) -> Result<Option<(CalendarRow, EventRow, i64)>> {
        let Some(uid) = invite.event.ical_uid.as_deref() else {
            return Ok(None);
        };
        let rows = self.store.events_by_ical_uid(uid)?;
        let mut found: Vec<(bool, CalendarRow, EventRow, i64)> = Vec::new();
        for row in &rows {
            let Some(calendar) = self.store.calendar_by_id(row.calendar_id)? else {
                continue;
            };
            if calendar.info.read_only || !calendar.info.subscribed {
                continue;
            }
            // In somebody else's shared calendar the answer would be theirs.
            let mine = me.is_none_or(|me| {
                self.store
                    .attendees_for_event(row.id)
                    .unwrap_or_default()
                    .iter()
                    .any(|guest| guest.is_self && same_address(&guest.email, me))
            });
            let original = row
                .event
                .original_start
                .as_deref()
                .and_then(original_timestamp);
            let shown = row.event.start_utc.unwrap_or_default();
            let start = match (invite.occurrence, original) {
                (None, None) => shown,
                (Some(wanted), Some(at)) if wanted == at => shown,
                (Some(wanted), None)
                    if !rows.iter().any(|other| {
                        other.calendar_id == row.calendar_id
                            && other
                                .event
                                .original_start
                                .as_deref()
                                .and_then(original_timestamp)
                                == Some(wanted)
                    }) =>
                {
                    let near = 400 * 86_400;
                    let Some(one) = expand_event_between(&row.event, wanted - near, wanted + near)?
                        .into_iter()
                        .find(|one| one.original_start == wanted.to_string())
                    else {
                        continue;
                    };
                    one.start_utc
                }
                _ => continue,
            };
            found.push((mine, calendar, row.clone(), start));
        }
        // Only a calendar with the user's own answer in it will do where a server has a say.
        found.retain(|(mine, calendar, _, _)| *mine || !calendar.info.supports_scheduling);
        found.sort_by_key(|(mine, _, row, _)| (!*mine, row.id));
        Ok(found
            .into_iter()
            .next()
            .map(|(_, calendar, row, start)| (calendar, row, start)))
    }

    /// `account` is the one that received the message, `sender` the address in its From.
    pub fn view_invitation(
        &self,
        invite: &Invitation,
        account: Option<i64>,
        sender: Option<&str>,
    ) -> Result<InvitationView> {
        let guests = &invite.event.attendees;
        let own = self.own_addresses();
        let received_by: Vec<String> = self
            .mail_addresses()
            .into_iter()
            .filter(|from| Some(from.account) == account)
            .map(|from| from.address)
            .collect();
        let is_organizer = invite
            .organizer
            .as_deref()
            .is_some_and(|address| own.iter().any(|mine| same_address(mine, address)));
        let guest_among = |addresses: &[String]| {
            guests
                .iter()
                .find(|guest| {
                    addresses
                        .iter()
                        .any(|address| same_address(address, &guest.email))
                })
                .map(|guest| guest.email.clone())
        };
        let me = guest_among(&received_by)
            .or_else(|| guest_among(&own))
            .filter(|_| !is_organizer);
        let wanted = match invite.method {
            InvitationMethod::Request | InvitationMethod::Cancel => me.as_deref(),
            _ => None,
        };
        let found = self.invited_event(invite, wanted)?;
        let answer = match (&found, &me) {
            (Some((_, row, start)), Some(me)) => {
                let changed = caldav_occurrence(&row.event, *start)?;
                let guests = self.store.attendees_for_event(row.id)?;
                changed
                    .map(|changed| attendee_rows(&changed.attendees, &guests))
                    .unwrap_or(guests)
                    .into_iter()
                    .find(|guest| same_address(&guest.email, me))
                    .map(|guest| guest.status)
            }
            _ => None,
        };
        let removable = match &found {
            Some((_, row, _)) => match (
                row.event.raw_ical.as_deref().and_then(organizer),
                &invite.organizer,
            ) {
                (Some((theirs, _)), Some(named)) => same_address(&theirs, named) && !is_organizer,
                _ => !is_organizer,
            },
            None => false,
        };
        let trusted = sender.is_some_and(|sender| match invite.method {
            InvitationMethod::Reply => guests
                .first()
                .is_some_and(|guest| same_address(&guest.email, sender)),
            _ => invite
                .organizer
                .as_deref()
                .is_some_and(|organizer| same_address(organizer, sender)),
        });
        Ok(InvitationView {
            me,
            answer,
            event: found.map(|(_, row, start)| (row.id, start)),
            removable,
            trusted,
        })
    }

    /// Answer an invitation as `me`. The answer goes out through the calendar's server when the
    /// event is in a calendar that has one, and by mail otherwise; then the event is also kept
    /// in a calendar, unless it was declined.
    pub fn answer(
        &self,
        invite: &Invitation,
        me: &str,
        account: Option<i64>,
        status: &str,
        now: i64,
    ) -> Result<Answered> {
        let found = self.invited_event(invite, Some(me))?;
        let raw = invite.event.raw_ical.as_deref().unwrap_or_default();
        if let Some((calendar, row, start)) = found {
            let name = calendar.info.name.clone();
            let mut draft = self
                .event_details(row.id, start)?
                .context("That event no longer exists.")?
                .draft;
            if draft.occurrence_start_utc.is_some()
                && (row.event.rrule.is_some() || row.event.rdate.is_some())
            {
                draft.scope = if invite.occurrence.is_some() {
                    EventEditScope::This
                } else {
                    EventEditScope::All
                };
            }
            if !calendar.info.supports_scheduling
                && invite.event.sequence.unwrap_or(0) >= row.event.sequence.unwrap_or(0)
            {
                // No server has brought the event up to date with this invitation.
                take_over(&mut draft, invite);
            }
            for guest in &mut draft.attendees {
                if same_address(&guest.email, me) {
                    guest.status = status.into();
                    guest.is_self = true;
                }
            }
            if !calendar.info.supports_scheduling {
                self.mail_reply(invite, me, status)?;
            }
            self.write_event(&draft, None, Told::Elsewhere, now)?;
            return Ok(Answered { calendar: name });
        }
        self.mail_reply(invite, me, status)?;
        if status == "declined" {
            return Ok(Answered { calendar: None });
        }
        let Some(calendar) = self.calendar_for_invitations(account)? else {
            return Ok(Answered { calendar: None });
        };
        let kept = answer_invitation(raw, me, status)?;
        if calendar.provider == LOCAL_PROVIDER {
            let mut events = parse_calendar_file(&kept)?.events;
            events.sort_by_key(|event| event.recurring_event_id.is_some());
            self.add_events(&calendar, events, now)?;
        } else {
            let remote = format!("local-invitation-{now:x}-{:016x}", rand::random::<u64>());
            let mut event = parse_event_resource(&remote, None, &kept)?;
            event.href = None;
            let write = CalendarWrite::Put {
                calendar: calendar.info.clone(),
                base_etag: None,
                event: event.clone(),
            };
            self.store.queue_calendar_write(
                calendar.account_id,
                calendar.id,
                &event,
                &write,
                &format!("event:{remote}:invitation"),
                now,
            )?;
        }
        Ok(Answered {
            calendar: calendar.info.name,
        })
    }

    fn mail_reply(&self, invite: &Invitation, me: &str, status: &str) -> Result<()> {
        let organizer = invite
            .organizer
            .as_deref()
            .context(tr("The invitation does not say who sent it, so it cannot be answered."))?;
        self.mail_answer(&invite.event, me, status, organizer)
    }

    /// Where an accepted invitation is kept: a calendar of the invited account, else one on this
    /// computer, else any other that can be written to. A calendar whose server handles
    /// invitations is left alone: it has its own copy or makes one, and a second would invite
    /// everybody again. `None` when the invited account has such a calendar.
    fn calendar_for_invitations(&self, account: Option<i64>) -> Result<Option<CalendarRow>> {
        let mut choices = Vec::new();
        for owner in self.store.accounts()? {
            for calendar in self.store.calendars_for_account(owner.id)? {
                if calendar.info.read_only || !calendar.info.subscribed {
                    continue;
                }
                let own = Some(owner.id) == account;
                if calendar.info.supports_scheduling {
                    if own {
                        return Ok(None);
                    }
                    continue;
                }
                let local = calendar.provider == LOCAL_PROVIDER;
                choices.push((!own, !local, !calendar.info.selected, calendar.id, calendar));
            }
        }
        Ok(choices
            .into_iter()
            .min_by_key(|choice| (choice.0, choice.1, choice.2, choice.3))
            .map(|choice| choice.4))
    }

    /// Note a guest's answer in the user's own event. Returns whether there was one to note.
    pub fn take_reply(&self, invite: &Invitation, sender: &str, now: i64) -> Result<bool> {
        if invite.method != InvitationMethod::Reply {
            bail!("This message is not an answer.");
        }
        let Some(reply) = invite
            .event
            .attendees
            .first()
            .filter(|guest| same_address(&guest.email, sender))
        else {
            return Ok(false);
        };
        let Some((calendar, row, start)) = self.invited_event(invite, None)? else {
            return Ok(false);
        };
        let own = self.own_addresses();
        let hosted = row
            .event
            .raw_ical
            .as_deref()
            .and_then(organizer)
            .is_none_or(|(address, _)| own.iter().any(|mine| same_address(mine, &address)));
        if calendar.info.supports_scheduling || !hosted {
            return Ok(false);
        }
        let mut draft = self
            .event_details(row.id, start)?
            .context("That event no longer exists.")?
            .draft;
        draft.scope = match invite.occurrence {
            Some(_) if row.event.rrule.is_some() || row.event.rdate.is_some() => {
                EventEditScope::This
            }
            _ => EventEditScope::All,
        };
        let Some(guest) = draft
            .attendees
            .iter_mut()
            .find(|guest| same_address(&guest.email, &reply.email))
        else {
            return Ok(false);
        };
        if guest.status != reply.status {
            guest.status.clone_from(&reply.status);
            self.write_event(&draft, None, Told::Elsewhere, now)?;
        }
        Ok(true)
    }
}

/// Bring an event up to date with a newer invitation to it.
fn take_over(draft: &mut EventDraft, invite: &Invitation) {
    let event = &invite.event;
    draft.title = event.summary.clone().unwrap_or_default();
    draft.location = event.location.clone().unwrap_or_default();
    draft.notes = event.description.clone().unwrap_or_default();
    draft.start_utc = event.start_utc.unwrap_or(draft.start_utc);
    draft.end_utc = event.end_utc.unwrap_or(draft.end_utc);
    draft.all_day = event.all_day;
    if let Some(zone) = &event.tz {
        draft.timezone.clone_from(zone);
    }
    if invite.occurrence.is_none() {
        draft.rrule.clone_from(&event.rrule);
    }
    draft.attendees = attendee_rows(&event.attendees, &draft.attendees);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use snail_core::calendar::CalendarInfo;
    use snail_core::store::{AttendeeRow, Store};

    use super::*;
    use crate::mail_model::MailModel;

    const DAY: i64 = 86_400;
    /// Monday 4 January 2027, 9:00 UTC.
    const START: i64 = 1_799_053_200;
    const NOW: i64 = START - 3 * DAY;

    struct Desk {
        store: Arc<Store>,
        model: CalendarModel,
        account: i64,
        seen: std::cell::Cell<i64>,
    }

    /// A mail that waits in the outbox, with its calendar part.
    struct Sent {
        subject: String,
        to: Vec<String>,
        invite: Invitation,
    }

    impl Desk {
        fn new() -> Self {
            let store = Arc::new(Store::open_in_memory().unwrap());
            let account = store
                .insert_account("imap", "me@example.test", Some("Me"), 0)
                .unwrap();
            let model = CalendarModel::new(store.clone()).with_mail(MailModel::new(store.clone()));
            Self {
                store,
                model,
                account,
                seen: std::cell::Cell::new(0),
            }
        }

        fn local(&self) -> i64 {
            self.model.create_calendar("Home", None, 0).unwrap()
        }

        fn caldav(&self, supports_scheduling: bool) -> i64 {
            let account = self
                .store
                .insert_account("caldav", "me@dav.test", None, 0)
                .unwrap();
            let info = CalendarInfo {
                remote_id: "/me/work/".into(),
                href: Some("https://dav.test/me/work/".into()),
                name: Some("Work".into()),
                selected: true,
                subscribed: true,
                supports_scheduling,
                ..Default::default()
            };
            self.store
                .apply_calendar_discovery(
                    account,
                    "caldav",
                    &snail_core::calendar::CalendarBatch {
                        calendars: vec![info],
                        ..Default::default()
                    },
                    0,
                )
                .unwrap();
            self.store.calendars_for_account(account).unwrap()[0].id
        }

        /// What has been queued to be sent since the last call.
        fn sent(&self) -> Vec<Sent> {
            let (rows, last): (Vec<(i64, String)>, i64) = self
                .store
                .with_db(|db| {
                    let mut statement = db.prepare(
                        "SELECT id, payload_json FROM pending_op
                         WHERE operation = 'send' AND id > ?1 ORDER BY id",
                    )?;
                    let rows: Vec<(i64, String)> = statement
                        .query_map([self.seen.get()], |row| Ok((row.get(0)?, row.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    let last = rows.last().map_or(self.seen.get(), |row| row.0);
                    Ok((rows, last))
                })
                .unwrap();
            self.seen.set(last);
            rows.into_iter()
                .map(|(_, payload)| {
                    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    let hash = payload["raw_hash"].as_str().unwrap();
                    let raw = self.store.cache().get(hash).unwrap().unwrap();
                    let parsed = snail_core::mime::parse_raw(&raw).unwrap();
                    Sent {
                        subject: parsed.subject.unwrap(),
                        to: parsed.to.into_iter().map(|to| to.address).collect(),
                        invite: snail_core::mime::calendar_invite(&raw).unwrap(),
                    }
                })
                .collect()
        }

        fn guests(&self, id: i64) -> Vec<(String, String)> {
            self.store
                .attendees_for_event(id)
                .unwrap()
                .into_iter()
                .map(|guest| (guest.email, guest.status))
                .collect()
        }
    }

    fn guest(email: &str) -> AttendeeRow {
        AttendeeRow {
            id: 0,
            event_id: 0,
            email: email.into(),
            display_name: None,
            role: "required".into(),
            status: "needs-action".into(),
            is_self: false,
        }
    }

    fn lunch(calendar_id: i64) -> EventDraft {
        EventDraft {
            event_id: None,
            occurrence_start_utc: None,
            calendar_id,
            title: "Lunch".into(),
            location: "Canteen".into(),
            notes: String::new(),
            start_utc: START,
            end_utc: START + 3600,
            all_day: false,
            timezone: "Europe/Berlin".into(),
            rrule: Some("FREQ=DAILY;COUNT=5".into()),
            reminders: Vec::new(),
            attendees: vec![guest("ann@example.test"), guest("bob@example.test")],
            scope: EventEditScope::All,
        }
    }

    fn invitation(sequence: i64, title: &str, only: Option<i64>) -> Invitation {
        let event = CalendarEvent {
            remote_id: "x".into(),
            ical_uid: Some("review@host.test".into()),
            summary: Some(title.into()),
            start_utc: Some(START),
            end_utc: Some(START + 1800),
            tz: Some("Europe/Berlin".into()),
            rrule: Some("FREQ=DAILY;COUNT=3".into()),
            sequence: Some(sequence),
            attendees: [guest("me@example.test"), guest("ann@example.test")]
                .iter()
                .map(super::super::calendar_attendee)
                .collect(),
            ..Default::default()
        };
        let host = ("host@host.test", Some("Host"));
        let text = invitation_for_guests(&event, InvitationMethod::Request, host, only).unwrap();
        snail_core::ical::parse_invitation(&text, None).unwrap()
    }

    #[test]
    fn guests_hear_what_concerns_them() {
        for caldav in [false, true] {
            let desk = Desk::new();
            let calendar = if caldav {
                desk.caldav(false)
            } else {
                desk.local()
            };
            let id = desk.model.save_event(&lunch(calendar), NOW).unwrap()[0];
            let sent = desk.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].subject, "Invitation: Lunch");
            assert_eq!(sent[0].to, ["ann@example.test", "bob@example.test"]);
            assert_eq!(sent[0].invite.organizer.as_deref(), Some("me@example.test"));
            assert_eq!(
                sent[0].invite.event.rrule.as_deref(),
                Some("FREQ=DAILY;COUNT=5")
            );

            // An alarm of the user's own is no news.
            let mut draft = desk.model.event_details(id, START).unwrap().unwrap().draft;
            draft.reminders = vec![snail_core::store::ReminderKind::MinutesBefore(5)];
            desk.model.save_event(&draft, NOW).unwrap();
            assert!(desk.sent().is_empty());

            // Opened on the third day, saved for all.
            let third = START + 2 * DAY;
            let mut draft = desk.model.event_details(id, third).unwrap().unwrap().draft;
            draft.title = "Long lunch".into();
            draft
                .attendees
                .retain(|guest| guest.email != "bob@example.test");
            draft.attendees.push(guest("cy@example.test"));
            desk.model.save_event(&draft, NOW).unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].subject, "Cancelled: Lunch");
            assert_eq!(sent[0].to, ["bob@example.test"]);
            assert_eq!(sent[1].subject, "Updated invitation: Long lunch");
            assert_eq!(sent[1].to, ["ann@example.test", "cy@example.test"]);
            assert_eq!(sent[1].invite.event.start_utc, Some(START));
            assert!(sent[1].invite.event.sequence > Some(0));

            // One day moved, one called off, then all of it.
            desk.model
                .move_timeline_occurrence(
                    id,
                    third,
                    third + 3600,
                    third + 7200,
                    EventEditScope::This,
                    NOW,
                )
                .unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 1, "caldav {caldav}");
            assert_eq!(sent[0].invite.occurrence, Some(third));
            assert_eq!(sent[0].invite.event.start_utc, Some(third + 3600));
            assert_eq!(sent[0].to.len(), 2);

            let second = START + DAY;
            desk.model
                .delete_event(id, second, EventEditScope::This, NOW)
                .unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].invite.method, InvitationMethod::Cancel);
            assert_eq!(sent[0].invite.occurrence, Some(second));
            assert_eq!(desk.guests(id).len(), 2, "the series keeps its guests");

            desk.model
                .delete_event(id, START, EventEditScope::All, NOW)
                .unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].subject, "Cancelled: Long lunch");
            assert_eq!(sent[0].invite.occurrence, None);
        }
    }

    #[test]
    fn nobody_is_bothered_about_the_past_or_where_a_server_writes() {
        let desk = Desk::new();
        let local = desk.local();
        desk.model
            .save_event(&lunch(local), START + 30 * DAY)
            .unwrap();
        assert!(desk.sent().is_empty());
        let served = desk.caldav(true);
        let id = desk.model.save_event(&lunch(served), NOW).unwrap()[0];
        desk.model
            .delete_event(id, START, EventEditScope::All, NOW)
            .unwrap();
        assert!(desk.sent().is_empty());
    }

    #[test]
    fn a_server_gets_the_organizer_and_the_time_zone() {
        let desk = Desk::new();
        let served = desk.caldav(true);
        let id = desk.model.save_event(&lunch(served), NOW).unwrap()[0];
        let raw = desk
            .store
            .event_by_id(id)
            .unwrap()
            .unwrap()
            .event
            .raw_ical
            .unwrap();
        assert!(raw.contains("ORGANIZER:mailto:me@dav.test"), "{raw}");
        assert!(raw.contains("BEGIN:VTIMEZONE") && raw.contains("TZID:Europe/Berlin"));
    }

    #[test]
    fn a_changed_occurrence_on_a_server_shows_its_own_texts() {
        let desk = Desk::new();
        let calendar = desk.caldav(false);
        let id = desk.model.save_event(&lunch(calendar), NOW).unwrap()[0];
        let second = START + DAY;
        let mut draft = desk.model.event_details(id, second).unwrap().unwrap().draft;
        draft.title = "Dinner".into();
        draft.scope = EventEditScope::This;
        assert_eq!(desk.model.save_event(&draft, NOW).unwrap(), [id]);
        let title = |at| {
            let details = desk.model.event_details(id, at).unwrap().unwrap().draft;
            (details.title, details.scope)
        };
        assert_eq!(title(second), ("Dinner".into(), EventEditScope::This));
        assert_eq!(title(START), ("Lunch".into(), EventEditScope::All));
    }

    #[test]
    fn a_guests_answer_is_noted_only_from_the_guest() {
        let desk = Desk::new();
        let id = desk.model.save_event(&lunch(desk.local()), NOW).unwrap()[0];
        let request = desk.sent().remove(0).invite;
        let reply = |occurrence: bool| {
            let mut event = request.event.clone();
            if occurrence {
                event.raw_ical = Some(
                    invitation_for_guests(
                        &event,
                        InvitationMethod::Request,
                        ("me@example.test", None),
                        Some(START + DAY),
                    )
                    .unwrap(),
                );
            }
            let text =
                serialize_attendee_reply(&event, "ann@example.test", "accepted", "me@example.test")
                    .unwrap();
            snail_core::ical::parse_invitation(&text, None).unwrap()
        };
        let view = |sender| {
            desk.model
                .view_invitation(&reply(false), Some(desk.account), Some(sender))
                .unwrap()
        };
        assert!(!view("eve@example.test").trusted && view("Ann@example.test").trusted);
        let answers = || desk.guests(id);
        assert!(
            !desk
                .model
                .take_reply(&reply(false), "eve@example.test", NOW)
                .unwrap()
        );
        assert_eq!(answers()[0].1, "needs-action");
        assert!(
            desk.model
                .take_reply(&reply(true), "ann@example.test", NOW)
                .unwrap()
        );
        assert_eq!(answers()[0].1, "needs-action", "one day is not every day");
        assert!(
            desk.model
                .take_reply(&reply(false), "ann@example.test", NOW)
                .unwrap()
        );
        assert_eq!(answers()[0], ("ann@example.test".into(), "accepted".into()));
        assert_eq!(answers()[1].1, "needs-action");
        assert!(desk.sent().is_empty(), "an answer is not passed on");
    }

    #[test]
    fn an_answered_invitation_is_kept_and_brought_up_to_date() {
        for caldav in [false, true] {
            let desk = Desk::new();
            if caldav {
                desk.caldav(false);
            } else {
                desk.local();
            }
            let account = Some(desk.account);
            let invite = invitation(0, "Review", None);
            let host = Some("host@host.test");
            let view = desk.model.view_invitation(&invite, account, host).unwrap();
            let me = view.me.unwrap();
            assert_eq!(me, "me@example.test");
            assert_eq!(view.event, None);
            let kept = desk
                .model
                .answer(&invite, &me, account, "accepted", NOW)
                .unwrap();
            assert!(kept.calendar.is_some());
            let sent = desk.sent();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].to, ["host@host.test"]);
            assert_eq!(sent[0].subject, "Accepted: Review");
            assert_eq!(sent[0].invite.event.attendees.len(), 1);
            let view = desk.model.view_invitation(&invite, account, host).unwrap();
            assert_eq!(view.answer.as_deref(), Some("accepted"));
            let (id, _) = view.event.unwrap();

            // The host renames it; then moves one day, which is answered on its own.
            let newer = invitation(3, "Second review", None);
            desk.model
                .answer(&newer, &me, account, "tentative", NOW)
                .unwrap();
            let row = desk.store.event_by_id(id).unwrap().unwrap().event;
            assert_eq!(row.summary.as_deref(), Some("Second review"));
            assert_eq!(
                organizer(row.raw_ical.as_deref().unwrap()).unwrap().0,
                "host@host.test"
            );
            let one = invitation(4, "Third review", Some(START + DAY));
            desk.model
                .answer(&one, &me, account, "declined", NOW)
                .unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[1].invite.occurrence, Some(START + DAY));
            assert_eq!(sent[1].subject, "Declined: Third review");
            let view = desk.model.view_invitation(&one, account, host).unwrap();
            assert_eq!(view.answer.as_deref(), Some("declined"));
            let view = desk.model.view_invitation(&newer, account, host).unwrap();
            assert_eq!(view.answer.as_deref(), Some("tentative"));

            // It is the host's meeting: changes here are not sent to the other guests, but a
            // new answer goes to the host.
            let mut draft = desk.model.event_details(id, START).unwrap().unwrap().draft;
            draft.title = "My name for it".into();
            desk.model.save_event(&draft, NOW).unwrap();
            assert!(desk.sent().is_empty());
            let mut draft = desk.model.event_details(id, START).unwrap().unwrap().draft;
            for guest in &mut draft.attendees {
                if guest.is_self {
                    guest.status = "accepted".into();
                }
            }
            desk.model.save_event(&draft, NOW).unwrap();
            let sent = desk.sent();
            assert_eq!(sent.len(), 1, "caldav {caldav}");
            assert_eq!(sent[0].to, ["host@host.test"]);
            desk.model
                .delete_event(id, START, EventEditScope::All, NOW)
                .unwrap();
            assert!(desk.sent().is_empty());
        }
    }

    #[test]
    fn an_answer_goes_out_without_any_calendar_and_only_from_the_invited_address() {
        let desk = Desk::new();
        let invite = invitation(0, "Review", None);
        let answered = desk
            .model
            .answer(
                &invite,
                "me@example.test",
                Some(desk.account),
                "accepted",
                NOW,
            )
            .unwrap();
        assert_eq!(answered.calendar, None);
        assert_eq!(desk.sent().len(), 1);
        assert!(
            desk.model
                .answer(
                    &invite,
                    "ann@example.test",
                    Some(desk.account),
                    "accepted",
                    NOW
                )
                .is_err()
        );
        assert!(desk.sent().is_empty());
    }
}
