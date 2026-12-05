# Connect another mail account

Choose **Connect another mail provider** on first run, or **Settings → Accounts → Add account → Other mail provider**. Snail checks that both the receiving and sending servers accept your sign-in before saving the account. It does not send a test message. Choose the folders to keep offline, then start the first sync.

## IMAP and SMTP

For providers that support password authentication, enter your mail address and choose **Find settings**. Snail checks secure DNS SRV records first, then Thunderbird's provider database and the domain's HTTPS autoconfig. These lookups do not send your address or password. Review the incoming and outgoing server names, or use **Edit server settings** to enter the hostnames, ports, usernames and encryption modes supplied by your provider. Snail requires TLS or STARTTLS and does not fall back to a cleartext login. Mailbox roles such as Sent and Trash come from IMAP's SPECIAL-USE flags where the server supplies them. [RFC 6186 service discovery](https://www.rfc-editor.org/rfc/rfc6186) · [Thunderbird autoconfig format](https://wiki.mozilla.org/Thunderbird:Autoconfiguration:ConfigFileFormat) · [RFC 6154 special-use mailboxes](https://www.rfc-editor.org/rfc/rfc6154)

- **Fastmail** fills in its IMAP and SMTP endpoints. Use an app password with Mail access. For a custom domain, select Fastmail explicitly and use your Fastmail login address, or enter the servers and usernames manually. [Fastmail server settings](https://www.fastmail.help/hc/en-us/articles/1500000278342-Server-names-and-ports)
- **Yahoo** fills in its IMAP and SMTP endpoints. Generate an app password in Yahoo Account Security. [Yahoo server settings](https://help.yahoo.com/kb/imap-settings-sln4075.html)
- **Proton Bridge** connects to a running Bridge on the same computer. Copy the Bridge password from **Mailbox details**, not your Proton login password. Open the Bridge settings, export its TLS certificate and choose the **public certificate** in Snail. Do not select the private key. Snail uses the selected certificate only for this account and only on the loopback address. If Bridge isn't using default ports or STARTTLS, copy the values from **Mailbox details** into **Edit server settings**. [Proton Bridge settings](https://proton.me/support/comprehensive-guide-to-bridge-settings)

## Microsoft 365 and Outlook.com

Select **Microsoft**, enter the mailbox address and sign in in the browser. Snail requests delegated IMAP and SMTP access and does not ask for your Microsoft password. Exchange Web Services and ActiveSync are not used. The mailbox needs IMAP and Authenticated SMTP to be available. On a managed account, ask the administrator whether these protocols and consent for the application are allowed. [Microsoft OAuth for IMAP and SMTP](https://learn.microsoft.com/en-us/exchange/client-developer/legacy-protocols/how-to-authenticate-an-imap-pop-smtp-application-by-using-oauth) · [Exchange Online Authenticated SMTP settings](https://learn.microsoft.com/en-us/exchange/clients-and-mobile-in-exchange-online/authenticated-client-smtp-submission)

A build can supply **SNAIL_MICROSOFT_CLIENT_ID** at compile time. If no client ID is built in, Settings accepts a public client ID. To register one:

1. In Microsoft Entra, create an app registration for organizational and personal Microsoft accounts.
2. Under **Authentication**, add the **Mobile and desktop applications** platform and register `http://localhost/oauth2callback`. Snail uses that path with a temporary loopback port.
3. Add delegated **IMAP.AccessAsUser.All** and **SMTP.Send** under Office 365 Exchange Online. Grant consent where your organization requires it.
4. Use the application's **Application (client) ID**. No client secret is used.

[Microsoft desktop redirect URI configuration](https://learn.microsoft.com/en-us/entra/identity-platform/reply-url)

## Reconnect

**Settings → Accounts** shows each account's connection state, most recent successful sync and current failure, if any. **Reconnect** reauthorizes or replaces the password without removing the account, its messages, or its selected folders. Fix the credential that was rejected, then retry. An authentication failure does not consume the normal retry attempts for queued outgoing mail.

Passwords and refresh tokens are stored through the OS keychain or Snail's optional encrypted fallback. Local mail collection settings contain server details and public certificates, not passwords or tokens.

For release verification, test the sign-in and a round trip with a personal Outlook.com mailbox, an Exchange Online mailbox that allows IMAP and SMTP, and each password-based provider. The repository's `scripts/imap-test/run-d2.sh` tests setup and reconnect against disposable Dovecot and SMTP servers using STARTTLS. It does not need a hosted account.
