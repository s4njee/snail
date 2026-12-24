# What Snail deletes on a server

Every place where Snail removes something from a mail, calendar, contacts or feed server, what
stops it from hitting the wrong thing, and the test that says so. A new one belongs in this list.

"Empty Trash" is only for mail kept on this computer: Snail has none for server accounts and never deletes a message for good: Trash is a
move. It never sends a plain IMAP `EXPUNGE`, which would also remove mail that another client had
marked.

| What | How | Guard | Test |
| --- | --- | --- | --- |
| Trash, archive, junk and moves over IMAP | `UID MOVE`, or `UID COPY`, `\Deleted` and `UID EXPUNGE` of that one UID | The folder's `UIDVALIDITY` has to be the one the UID came from | `a_change_queued_for_a_replaced_folder_does_not_touch_the_new_mail`, `moving_a_message_leaves_mail_another_client_marked_deleted` |
| Trash and moves on Gmail | Labels, by message id | Gmail never reuses a message id | `history_records_refile_delete_and_respect_pending_local_changes` |
| Replacing or discarding a draft over IMAP | `UID EXPUNGE` of that UID, after the new copy is stored | Draft ids carry the `UIDVALIDITY` | `discarding_a_draft_from_a_replaced_folder_leaves_the_new_drafts` |
| Replacing or discarding a draft on Gmail | The Drafts API | The draft still has the message id Snail last saw | `draft_requests_use_the_stable_draft_id_and_the_current_message_version` |
| Deleting a folder | `DELETE`, only for folders the person made | Asks first, refuses with changes still queued, and refuses if the folder was made again since it was last synced | `a_folder_replaced_on_the_server_is_not_deleted` |
| Deleting a Gmail label or filter | By id; the mail stays | For a blocked sender, the filter still has to be the one Snail made | `sender_filter_creates_trash_rule_and_refuses_to_remove_a_changed_rule` |
| Deleting an event | CalDAV and Google, `If-Match` | A changed event is a conflict to settle. With no ETag stored, CalDAV checks that the address still holds that event | `deleting_without_an_etag_looks_at_the_address_first` |
| Deleting a reminder | CalDAV and Google Tasks with `If-Match`, Todoist by id | Refuses without an ETag | `discovery_finds_only_writable_vtodo_and_conflict_leaves_server_intact` |
| Unsubscribing from a feed | The feed service, by feed id | Only when the person removes the feed | the `feed_service` tests |
| Server filters | Replaces only the script named for Snail | Asks before taking over from another script | `filters_go_to_the_server_and_come_off_again` |

## The other direction: mail deleted elsewhere

A message that is gone from the server goes from this computer too.

- **IMAP.** A message goes when its folder no longer lists its UID, or when the folder has a new
  `UIDVALIDITY`, and then what the folder holds now is fetched again. A message with a change still
  waiting to be sent is kept until that is settled.
- **Gmail.** The change history says what was deleted. After about a week without a sync Gmail no
  longer has that history, so Snail starts over, and once it is up to date it compares every stored
  message with Gmail's own list: labels are corrected, and a message missing from the list is
  removed only when Gmail says that this one message does not exist
  (`catching_up_removes_what_gmail_deleted_and_refiles_the_rest`).
