# A send that a reply stops waits for reads that answered

An approved send planned "unless they reply" went out once the app's poll
clock had passed its time by 20 seconds. The clock is set when a poll starts,
so a poll that failed counted as one that found no reply. So did a read that
began before the send's time, a read of another part of the same app, and a
read Magnus made for something else.

Now it goes only when the server's own poll of each read its reply could come
in began at or after its time, answered, and had its new items matched to what
waits on them.

- **Which reads.** The ones of the send's own product (`gmail_…` for a Gmail
  send), and any other polled read of the app that has answered for this person
  before. A part of an app the person never had, such as Google Chat, holds
  nothing back. When that leaves none, all of the app's polled reads.
- **Matching that fails is read again.** If a plan could not be stopped, or the
  senders waited on could not be loaded, the read does not count and its items
  stay new for the next one.
- **Reads that keep failing.** After an hour without them
  (`PLAN_UNREAD_WAIT_MINUTES`) the message goes back to the person as a plain
  staged send, as it already did when nothing watched the app. It is never sent
  on a guess and never waits unseen for good.
- **Where it is kept.** In memory, not in the log: after a restart the next poll
  says it again, and the hour starts over.

The poll clock stays what it was, the schedule of polls.
