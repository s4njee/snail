# Feed services

Snail can sync Feeds with the service your phone's reader uses, so an article read or starred in
one place is read or starred in the other. Connect one in **Settings → Feeds → Feed service**. One
service is connected at a time, and none is needed: without one, Snail fetches each feed from its
own site.

| Service | What to enter |
|---|---|
| FreshRSS | The server's address, your username and your **API password**. Turn on API access in FreshRSS and set the API password in your profile. |
| Miniflux 2.0.51 or later | The server's address and an **API key** from Settings → API Keys, with the username empty. A username and password also work. |
| Feedbin, The Old Reader, BazQux Reader | The email address or username and password you sign in with. |
| Google Reader API | Any other server with this API: its address, username and password. |

An address must be `https://`, except on your own network. The password is kept in the system
keychain. Snail does not follow a redirect while signing in, so the password goes only to the
address you gave.

Inoreader is not supported yet: its API needs an app registered with Inoreader.

## What syncs

- **Subscriptions, names and folders.** Subscribing, unsubscribing, renaming and moving a feed go
  both ways. Snail shows a feed in one folder; a service that files it in several keeps the others.
- **Read and starred state**, both ways.
- **Articles** come from the service. The first sync brings everything unread and starred, and the
  last 30 days of the rest.

Snail asks for news every 15 minutes while it is open and once Feeds has been opened, and sends
your changes a few seconds after you make them. Changes made offline wait and are sent at the next
sync. If something is changed in both places before a sync, the change made in Snail wins. A change
the service refuses five times is dropped, with a note in the log.

## Feeds the service does not have

They stay as they were, fetched from their own sites. To move them, turn on **Also add my feeds**
when you connect. A feed the service cannot read, such as one on your own network, stays in Snail
only. Newsletters read from Mail never leave Snail. Feeds you add later are added to the service.

Articles you already have are matched by their links. One that is read or starred on either side is
read or starred on both.

A feed unsubscribed elsewhere is removed from Snail with its articles, as if you had unsubscribed
here. If a service suddenly lists no feeds at all, Snail removes nothing and shows an error.

## Disconnecting

Your feeds and articles stay in Snail, and are fetched from their own sites again. Nothing changes
on the service. Changes still waiting to be sent are dropped.
