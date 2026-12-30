# Goals and non-goals

What holdall-fs wants to be, and what it doesn't. It helps us decide what to build, and others to see whether it fits them. Details are in [requirements.md](requirements.md).

**This page changes as we learn.** Nothing here is final, but a change to it is a decision: it gets its own commit that says why.

## Where we are today

Five people with a server of their own and more files than fit on a laptop. Most of them use Linux and reach the server over the internet. They usually cooperate, but any account or device may be taken over one day.

This is what we build and test for first. **It is not a goal to stay that small.**

## Goals

In this order. If two of them conflict, the upper one wins.

1. **Never lose data silently.** What was saved survives crashes, power cuts and lost connections. If something goes wrong, the user hears about it. If two people change the same file, both versions stay.
2. **Limit the damage a compromised user can do.** The server trusts no client, and damage can be undone.
3. **Feel like a local disk.** All files are visible in a normal folder, and saving never waits for the network. Every ordinary program works.
4. **Be fast.** With millions of files, with files of many gigabytes, and over slow connections. The network or the disk should be the limit, not our software. We measure instead of guessing; the targets are in [requirements.md](requirements.md), section 5.
5. **Make sharing easy.** With each other and with outsiders, without asking an admin.

Not all of this works yet; [README.md](README.md) says what does.

For how we work, this means: **quality comes before features.** Something missing is annoying, something wrong can cost files.

## Non-goals

They keep the project small enough to be done well. "Decided" was a clear decision, "likely" is where we are leaning, and "proposed" is only an assumption so far.

| We don't want | Why | |
|---|---|---|
| A complete copy of all files on every device | They don't fit. Syncthing does this well | Decided |
| Working offline for weeks | We are almost always connected. Without a connection, opened files stay readable and changes wait, but nothing more is optimized for it | Decided |
| A complete online workplace, with calendar, contacts, chat and documents edited in the browser | What we develop here is about files. Something like that could be built on top, as a separate layer | Decided |
| Symbolic links, hard links, extended attributes and Linux file permissions | They raise many questions, for example what a link means on another device or in a shared folder, and none of our uses needs them. Links and attributes are refused with an error; only "executable" is kept. Who may see a shared folder is something else, and is a goal | Likely |
| Several people typing in the same document | Needs support in every program. We keep both versions instead | Proposed |
| Several servers sharing the work, automatic failover | One server is much easier to get right, and enough for now. A backup covers its loss | Proposed |
| Hiding files from whoever runs the server | Encryption on the devices would prevent browser access, thumbnails and a readable copy for emergencies. The group knows its admin | Likely |
| Protecting files that a compromised user may read | Impossible. We only limit what else an attacker reaches | Proposed |
| Running databases or virtual machines from the folder | They write constantly and expect a real disk. SQLite databases work, but the rest is untested, and a local disk is the better place | Proposed |

## Not now

We may want these later, but they mustn't delay the goals. [backlog.md](backlog.md) has the complete list.

- A comfortable way to restore old versions and deleted files. The server keeps their contents from the start, also because sharing, merging and tracking changes may need them.
- A folder for Windows or macOS. Linux comes first, a browser covers the rest until then.
- Apps for phones. A web page comes first.
- Other access, such as WebDAV or SFTP
- Storage other than a local disk, such as S3
- Login through another service, such as OAuth
