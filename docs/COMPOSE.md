# Compose

Snail autosaves to Drafts. Open a draft from the message list to resume editing it. With Drafts
sync enabled for the account, Gmail drafts use Gmail’s Drafts API and IMAP accounts use the
server’s Drafts folder. You can start a draft on one device and continue it on another. If both
copies change before syncing, Snail keeps both rather than choosing one. Drafts marked for
OpenPGP encryption are saved on this device only.

**Send Later** uses the local time shown by the computer. Snail keeps the message in the outbox
across restarts and sends it when the scheduled time has arrived and Snail is running and online.
If Snail has quit by then, the message waits. To send with the window closed, turn on **Keep
running when the window is closed** in Settings, General. A Mac does this already. Open the scheduled count in the mail sidebar
to move a queued message back to Drafts.

If the connection drops just as a message is handed over, Snail can't know whether it left. It looks
for the message in your Sent folder, and otherwise lists it in the mail sidebar under **May have been
sent** for you to decide. It never sends such a message again by itself.

The body editor uses the system’s spelling dictionaries. Right-click an underlined word to see
suggestions or **Learn word**. On Linux, spell check needs Enchant 2 and a dictionary for one of the
system’s languages. The Hunspell dictionary packages for your distribution are sufficient when
the Enchant Hunspell backend is installed.

Selecting text in a message before clicking **Reply** quotes just the selection. If the new text
mentions an attachment and there isn’t one, Snail offers to attach a file or continue without it.
This check also runs when scheduling mail.

Paste a PNG, JPEG, GIF or WebP into the body, or drop an image file onto the body to insert it
inline. The editor shows a marker at the insertion point and lists the image below the body.
Deleting the marker removes the image from the outgoing message. Dropping files outside the body
adds ordinary attachments. Snail warns when the inline images and attachments would make a large
message. Mail providers may apply different limits.
