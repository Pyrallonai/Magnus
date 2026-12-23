# Every reply wakes its work, and triage reads only new items

## What was wrong

- One read of a watched app could bring the replies two open items waited
  on. Only the first item woke. The second reply was marked seen with it,
  so that work waited for its deadline, or for good when it had none.
- Triage was given the app's whole answer, not its new items. An old
  "urgent" message made every later arrival urgent, which skips the
  ten-minute gathering the owner chose for its cost
  (2026-11-25-new-items-gather-into-one-review). An old newsletter made one
  new message from a person pass for noise, and nothing woke for it.
- Urgency matched letters inside words and the app's field names: "ci" in
  "social" beside a field named `error` read as a CI failure.

## Choice

- Every reply in a read wakes the item it answers. A reply or other new
  item whose wake cannot start now (a review is going, the budget, the
  gathering) is left out of the recorded window, so the next read finds it
  new again. What did wake is recorded and does not wake twice.
- Triage, its optional model call included, sees only the new items that
  answer no open work.
- Urgency is read from whole words of the items' own values.

Triage still ignores a lone newsletter or receipt, and the wake budget is
as it was. Changing either trades cost against coverage and is decided
apart from these fixes.

## Tests

`two_replies_in_one_read_wake_both_items`,
`old_noise_in_the_inbox_does_not_hide_a_new_message` and
`urgency_is_read_from_whole_words_of_what_an_item_says` fail without this.
