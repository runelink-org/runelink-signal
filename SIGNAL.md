# Signal adapter

This lets a RuneLink host show one person's Signal chats, linked to their account like Signal Desktop is. It runs [signal-cli](https://github.com/AsamK/signal-cli) for that.

> Status: **experimental**. It was only tested with a [simulated Signal](runelink-signal-simulator/README.md) so far, never with a real account. Not security-audited, and not affiliated with Signal.

## Before you link an account

**Signal's encryption ends at this host.** Once you link your account:

- This host stores your messages and files from then on, including what others send you.
- **Your home host can read them too, and write as you**, even if you run this host yourself, because everything you see and do in a client passes through your home host. If your account is on `runelink.chat`, whoever runs `runelink.chat` can read your Signal messages, send messages to anyone you know in Signal, and change your groups.
- The people you write with don't notice any of this. They only see their messages as delivered once this host has them, also while your phone is off.
- Whoever gets into the `data_dir`, or your RuneLink account, can read new messages and send as you.
- Signal doesn't support other apps and can lock you out for using one.

Agents and apps that are connected to your RuneLink account can read and send too.

## How Signal appears

- **Chats** are DM channels on this host. A one-to-one chat appears with its first message after linking, whoever sends it, and groups appear right away. There is no history from before.
- **Contacts** are users of this host with the names from your phone. People you haven't saved have the name they chose themselves, followed by "(unsaved)", as they can call themselves anything. Nobody can log in as contacts, and their phone numbers are never stored here. The user `signal` tells you when something needs your attention.
- **Your own messages** are yours, whether you send them here or on your phone. "Note to Self" is a chat with a user of that name.
- **Edits, deletions, and replies** work both ways, within Signal's limits: messages can be edited ten times, and edited or deleted for a day. A reply to a message that this host doesn't have quotes what the reply says it was, marked as not found, since that can be made up. Messages with files, and those from your phone that show more here than Signal has, such as the name you gave someone, can only be edited on your phone.
- **Reactions** work both ways, with any emoji. As in Signal, everyone has one reaction to a message, so another one replaces it. Clients may only offer some emoji to react with. A message can have 20 different ones here, and a reaction that arrives before its message, such as while you have to confirm a new safety number, is missing.
- **Text** from others shows exactly as they wrote it, without any formatting. Your own Markdown is sent as you typed it.
- **Photos, videos, voice messages, and files** work both ways, with up to 100 MiB in total for a message from here. What others send is stored like any upload to this host, with the same limits: `max_asset_bytes` for each, and `max_daily_upload_bytes` for what each person sends within a day. A file that is over them, or that signal-cli couldn't download, is only mentioned, such as `[Photo: open Signal to view it]`, and so are those after the first ten of a message.
- **View-once media, stickers, polls**, and other things that can't be shown are only mentioned too. signal-cli still downloads view-once media, and this host deletes that as soon as it has the message. Receipts, stories, and calls are left out.
- **Disappearing messages** are deleted here when their time is over, counted from when they arrive or are sent here. A short one can be gone before you see it, but your phone still has it.
- **Reading** a message on your phone marks it as read here, but not the other way around. **Typing** shows both ways.
- **Starting a chat** with a contact only works on this host, such as with `rune dm create --user <CONTACT> --target-host <THIS HOST>`. Clients that create DM channels on your home host, such as the web client, get an error, since other hosts can't reach your contacts.
- **Groups** follow Signal: who is in them, who is an admin, and their titles. What you change here is changed in Signal first, if you may. Leaving a group here also deletes it here, while leaving it on your phone keeps what you have. New groups have to be created on this host, such as with `rune dm create --group --title Trip --user <CONTACT> --target-host <THIS HOST>`.

### When something isn't sent

Messages are sent in the background. If one wasn't sent, `signal` replies to it with the reason. If the connection broke in the middle, nobody can know whether it was sent, so it isn't sent again, and `signal` asks you to check on your phone. A message that couldn't be sent for an hour, such as while signal-cli is down, isn't sent anymore, and nor is an edit, a deletion, or a reaction after a day.

**When a contact's safety number changes**, nothing is sent to them, and what they write waits, until you confirm the new one. Your phone can also do that by itself, such as when you go on writing there, and signal-cli then follows it. Otherwise, `signal` tells you in the chat with them. It mostly means that they have a new phone, but it could also be someone who pretends to be them, so compare the number on your phone or ask them in person. To go on, reply `trust` to that very message, as anything else is a message to them. What they wrote then arrives, if it isn't older than two weeks. In a group, the others still get your messages.

**When a contact's phone number belongs to someone else now**, because they deleted their account, signal-cli sends your next message to the new owner. This host only finds out afterward. It then tells you, and sends nothing more in that chat. Only a change to signal-cli can keep that one message from being sent.

## Set it up

You need Postgres, a public host name with HTTPS, or another port of one, and an account on another RuneLink host. Host names of private networks only work if your home host is on the same one, as in local development. If your home host sets `allowed_users`, that must also have a user of this host.

1. Install [signal-cli](https://github.com/AsamK/signal-cli/releases). Its normal release needs Java. The adapter is written for 0.14.11, and warns about other versions. Signal changes over time, so keep it up to date.
2. Build the host with `cargo build --release -p runelink-server`, which creates `target/release/runelink-server`.
3. Create a database that nothing else uses, such as with `createdb runelink_signal`. The host creates its tables itself.
4. Copy the config with `install -m 600 runelink-server/config.example.toml config.toml`, so that only your own user of the machine can read it, and create the `key_dir` with `mkdir -m 700`. They hold the password of the database and the host's identity. The `data_dir`, which the host creates, holds your Signal account, the database your messages, and the `asset_dir` your files, so nobody else should have access to those either.
5. In the config, set `public_host`, `public_port`, `database_url`, and `key_dir`, and **change** the line `secure = false` to `secure = true`. A second line for it isn't valid. Uncomment `bind_host` and `bind_port`, and set them to where only the proxy of the next step connects:

    ```toml
    bind_host = "127.0.0.1"
    bind_port = 17000
    ```

    Then add your account right below the settings of the `[[hosts]]` entry. Never use the same `data_dir` or `port` for two hosts:

    ```toml
    [hosts.signal]
    user = "alice@example.com"
    data_dir = "/home/your-user/.local/share/runelink/signal-cli"
    ```

6. Put a proxy with HTTPS in front of it, such as Caddy with the first part of `deploy/Caddyfile.example`.
7. Start the host with `RUNELINK_CONFIG=config.toml target/release/runelink-server`. It runs signal-cli itself, and stops it when it is stopped. Check from another machine that `curl https://your-host/ping` works, with the port if it isn't 443, and that `user` is your account.
8. While it runs, run `RUNELINK_CONFIG=config.toml target/release/runelink-server link-signal`, and scan the code with your phone under **Settings > Linked devices**.

Only `user` can use the host. Everyone else is refused, on other hosts too. The host refuses to start if `user` is changed later, and stops Signal if your account on your home host is deleted and someone takes its name. For another person or Signal account, start over with a new database and `data_dir`.

- **Run it on a machine that only you use.** signal-cli listens on a port of the machine (`port`, 7583 by default) that asks for no password, so every user and program there can read and send as you.
- **Keep it running.** Signal holds messages for a device that is away, but unlinks it after about 45 days, and also if the phone isn't used for long.
- **When your account can't be used**, `signal` tells you, and nothing can be sent. If this host is no longer under your phone's linked devices, run `link-signal` again to go on. Your chats stay. Messages from in between only stay on your phone.
- **Back up the database and the `asset_dir`**, encrypted, and not for long, since backups also keep messages that disappear. Don't restore an old copy of the `data_dir`. Link again instead.
- **Watch the disk.** signal-cli downloads everything that anyone sends, up to 150 MiB each, before this host can check any limit, and this host deletes those copies after 10 to 20 minutes. So someone could fill the disk, and it is best if the `data_dir` is on another one than the database.
- **Messages can get lost** if signal-cli stops right after it receives them. Your phone still has them.
- **To stop for good**, remove the device on your phone, stop the host, and delete the `data_dir`, the `asset_dir`, the database, and the backups. Deleting your RuneLink account isn't enough, and doesn't leave any groups in Signal.

To try it without an account, run `make signal-demo`, which [simulates Signal](runelink-signal-simulator/README.md#demo).

## The first try with a real account

1. Use a spare Signal account that shares no contacts or groups with your main one, and a machine that only you use. Run a single host there, with a new database and `data_dir`.
2. Set it up as above. For this, your home host must not use `allowed_users`.
3. Check `user`, and that `curl https://your-host/ping` answers, before you run `link-signal`.
4. Take one contact and one small group, who all know about the test. Before you send anything, compare names, members, and admins with the phone.
5. Send text, replies, reactions, photos, files, edits, deletions, and disappearing messages both ways, and check each on the phone.
6. Stop the host, send something from the phone, and start the host again.
7. Have the contact install Signal again. Sending should then wait for `trust`.
8. Optionally, change a group last: create one here, rename it, add and remove someone, make them an admin and no admin again, and leave it. Compare each step with the phone.
9. To finish, remove the linked device on the phone, and then delete the `data_dir`, the `asset_dir`, and the database.

Only this can show a few things, so look out for them:

- Whether signal-cli trusts a contact's new key without `trust` once the phone does, and when the notice about it appears.
- Whether messages that were held arrive right after the phone confirms a new safety number. They may only do so once signal-cli's event stream is connected again, such as after restarting the host.
- What signal-cli says when a phone number has a new owner.
- Whether messages that can't be decrypted arrive without a sender.
- Whether the first messages after linking arrive.
- Whether other messages still arrive while a large file is sent or received, and whether the `attachments` in the `data_dir` are gone soon after.
- Whether photos from here show as photos in Signal, and voice messages from Signal play here.
- What Signal does when a group's only admin stops being one.
- How soon new names and blocked contacts show here. It should take ten minutes at most.

Everything else about signal-cli that this relies on is [listed with the simulator](runelink-signal-simulator/README.md#what-it-assumes-about-signal-cli). To compare what it sends, read its events with `curl -N http://127.0.0.1:7583/api/v1/events` while the host runs, and delete what you saved afterward. Stop `curl` before you stop the host, since signal-cli also receives messages for `curl` alone, which are then lost here.
