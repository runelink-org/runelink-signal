# Signal simulator

Stands in for signal-cli and Signal, to test the adapter and to try it without an account. It never contacts Signal, and it isn't part of releases.

It is one program with two sides:

- `signal-simulator serve` is a small Signal with made-up people, their groups, and their messages. It keeps everything in memory.
- With signal-cli's arguments, the same program is a fake signal-cli, linked to the simulated person's phone. The adapter runs it exactly like the real one, as its `command`. It finds the simulated Signal at `SIGNAL_SIMULATOR`, by default `http://127.0.0.1:7590`, and only keeps the linked account in its data directory.

The person whose account it is has the handle `me`. Their contacts are `ben`, `cara`, and `dan`, and `eve` is only in a group with them. The groups are "Climbing", whose admin is `ben`, and "Book club", whose admin is `me`.

## Demo

`make signal-demo` runs everything at once: a home host, a host with the adapter, and the simulated Signal, linked and with a few messages. It then says how to log in with a web client. It needs the Postgres server at `DATABASE_URL`, with a role that can create databases, and replaces the databases `runelink_signal_demo_home` and `runelink_signal_demo_adapter` each time.

## Doing things in Signal

`signal-simulator act` does something as someone. People are named by handle, groups by title, and messages by their text:

```bash
signal-simulator act say ben "Hi there"
signal-simulator act say cara "Who is in?" --to Climbing
signal-simulator act say me "From my phone" --to ben --quote "Hi there"
signal-simulator act say eve "Look" --to Climbing --attach image/png
signal-simulator act edit ben "Hi there" "Hello there"
signal-simulator act react me "Hello there" 👍
signal-simulator act delete ben "Hello there"
signal-simulator act timer ben 60
signal-simulator act change-safety-number ben
signal-simulator act approve-link
signal-simulator act unlink
```

`signal-simulator act --help` lists everything, and `signal-simulator state` shows what Signal has, which includes what the adapter sent. Tests send the same actions as JSON to `POST /act` and read `GET /state`. `act raw` delivers any event, in signal-cli's JSON, such as one that only a modified app would send.

## Making things go wrong

`signal-simulator act fault <fault>`:

- `crash`, `crash_before_send`, `crash_after_send`: signal-cli stops, now or around the next send.
- `slow_send`, `rate_limit`, `network_failure`, `unregistered`, `partial_send`: what happens to the next send.
- `drop_events`, `duplicate_event`: event streams close, or the next event arrives twice.
- `lose_files`: signal-cli can't download what comes with the next message.
- `offline`, `online`: signal-cli can't reach Signal, or can again. It leaves the account out if it starts offline.
- `hold_events`, then `release_events` or `release_events_reversed`: events arrive late, or in the wrong order.

## What it assumes about signal-cli

Everything here comes from the source and the JSON schemas of signal-cli 0.14.11, and nothing was compared with a running one that has an account. The first live test should check each point, and fix the simulator wherever it is wrong.

### Running and linking

- [ ] It answers `GET /api/v1/check` once it is ready, also without any account.
- [ ] `startLink` and `finishLink` work without an account, and the account is usable right after `finishLink`, without a restart.
- [ ] `finishLink` fails with "Link request timed out, please try again." if nobody scans the code.
- [ ] `listAccounts` gives each account's `aci`, and commands take it as `account`.
- [ ] After the phone removes the device, the account leaves `listAccounts` within a minute or so, commands that name it fail with code -32602, and the event stream only goes quiet.
- [ ] An account that couldn't reach Signal at startup is missing from `listAccounts`, but a command that names it tries again. It then downloads avatars, stickers, and stories, whatever it was started with.
- [ ] With `--trust-new-identities on-first-use`, also an account that was just linked trusts everyone's first key, but no later one.

### Events

- [ ] With `--receive-mode on-connection`, messages wait at Signal while nobody reads the events.
- [ ] Event IDs are `{start time}-{sequence}`. `Last-Event-ID` continues after that event, and an unknown one gives every event that is kept, up to 1000.
- [ ] A comment arrives at least every 15 seconds.
- [ ] Envelopes always have `sourceUuid`, except for sealed ones that can't be decrypted, and those of the person's phone are a `syncMessage` with a `sentMessage`, whose `destinationUuid` is missing in groups.
- [ ] An edit names the time of the version it replaces, not of the first one, and is an `editMessage` inside `sentMessage` when the phone sent it.
- [ ] A deletion names the time of the latest version.
- [ ] A reaction names the time of any version of the message, and replaces the person's earlier one. Taking one back is a reaction with `isRemove`.
- [ ] An admin's deletion of someone else's message is an `adminDelete`.
- [ ] Group changes arrive with `groupInfo.type` as `UPDATE`, and `listGroups` already has the change by then. So does `listContacts` for a changed timer.
- [ ] Changed contacts arrive as a `syncMessage` with a `type`.
- [ ] Reading on the phone arrives as `readMessages`, which may only name the latest message.
- [ ] Before an event arrives, everything that came with it is in `attachments` in the data directory, under its `id`, view-once media too. What couldn't be downloaded is missing there.
- [ ] Text over 2 KB comes with an attachment of type `text/x-signal-plain`, and is whole if that could be downloaded.
- [ ] An edit of a message with files has those again.
- [ ] Mentions are one U+FFFC character each, with places in UTF-16 units.
- [ ] Messages that can't be decrypted arrive as an event with an `exception`.
- [ ] A message from someone whose new key isn't trusted arrives as an event with an `UntrustedIdentityException`, and as itself once `trust` was run. A blocked contact's messages don't arrive.

### Sending

- [ ] `send` takes a `timestamp` in the past, and that names the message for everyone.
- [ ] `editTimestamp` and `targetTimestamp` take the time of the latest version, also for `sendReaction`.
- [ ] `attachments` takes paths, and the files keep their names. Other commands still get answers during a long upload.
- [ ] An edit keeps the quote only if it is sent again.
- [ ] Results have one entry for each recipient, without the person's own devices.
- [ ] If nobody got it, the command fails with the results in `error.data.response`: code -4 if no key was trusted, -5 if all were rate limited, and otherwise -1, even for network failures.
- [ ] Sending to someone whose new key isn't trusted fails with `IDENTITY_FAILURE`, and `listIdentities` then has the new key as `UNTRUSTED`. If they write first, it only has it shortly after the event. `trust` with `trustAllKnownKeys` trusts only the key that is listed.
- [ ] If a contact's account is gone, signal-cli looks up their number and sends to whoever has it now. `recipientAddress` then has the other one's `uuid`, or none.
- [ ] The chat's timer applies to what is sent without naming it.
- [ ] `noteToSelf` reaches the phone.
- [ ] Contacts see typing for about 15 seconds after each `sendTyping`.

### Contacts and groups

- [ ] `listContacts` with `allRecipients` has everyone in the person's groups, with the names from the phone in `name` and `nickName`, and those only for Signal in `nickGivenName` and `nickFamilyName`.
- [ ] `listGroups` leaves the person out of `members` after they left, with `isMember` false. It gives no members if it couldn't load what the group is like.
- [ ] `updateGroup` without a `groupId` creates a group and returns its `groupId`.
- [ ] Adding someone who has to accept first makes them a pending member.
- [ ] `quitGroup` refuses to leave a group without an admin unless `admin` names the next one.
- [ ] `listIdentities` has one entry for each contact, whose `fingerprint` changes with the safety number.

The simulator leaves out what the adapter doesn't use, such as calls, stories, polls, usernames, profile changes, and message requests. Its people's apps also accept edits and deletions of any age.
