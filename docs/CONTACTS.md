# Contacts in Snail

## Set up contact sync

- **Gmail** — In Settings → Accounts → Contacts, select **Enable read-only contacts** for the
  Gmail account you want. Sign in as that same account. A custom Google OAuth project must enable
  the [Google People API](https://developers.google.com/people/v1/contacts) and have the appropriate
  Contacts scopes configured on its consent screen. This permission is separate from mail and
  calendar sign-in. Select **Allow adding contacts** only if you also want to create contacts
  from a sender card. Google requires its broader Contacts scope for creation, but Snail does
  not use it to edit or delete existing contacts.
- **iCloud** — Snail uses the app-specific password already saved for your iCloud mail account.
  It discovers the address books over HTTPS using
  [CardDAV](https://www.rfc-editor.org/rfc/rfc6352.html), and creates new contacts in the default
  writable address book when the server identifies it.

Contact sync runs on the same cadence as calendars, with a separate background task so it does
not delay mail. **Sync contacts now** refreshes that account on demand. If sync fails, Snail
keeps the last saved contacts. Provider contacts are stored per account in the local database and
removed from that database when the account is removed. Other mail account types continue to use
addresses collected from mail for autocomplete.

## Use the sender card

Click the sender's name or avatar in the message reading pane to see the message's actual sender
address, plus any other email addresses or phone numbers from your saved contact. A saved name or
photo does not authenticate a sender. Photos come from saved contacts, not from remote content in
the message.

Use **Copy address** to copy the sender address, **New message** to prefill a draft, and
**Mail with this person** to search locally stored mail for the sender and their saved aliases as
senders or recipients. Compose suggestions use the sending account's contacts.

**Add to Google Contacts** and **Add to iCloud Contacts** save only the sender's name and
address. Edit or delete contacts in Google Contacts or iCloud Contacts.
