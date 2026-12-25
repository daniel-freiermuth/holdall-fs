# Backlog

All open work, in one place. `requirements.md` says what we need and why, `design.md` says how it works, and this file says what is still to do.

## How it works

- **Inbox:** anyone adds anything here, in any form. One vague line is enough.
- **Now:** what is being worked on, at most two items.
- **Next:** in order, the most important first. Each item says why it matters and when it is done.
- **Later:** grouped by milestone, roughly in order. One or two lines each.
- **Ideas:** may never happen. They need a decision or a reason first.

Rules:

1. **Items get more concrete as they move up.** Details for far-off items would be outdated before they are used.
2. **Things found along the way are added at once**, not fixed in passing, unless they block the current item. Possible data loss goes to the top of Next.
3. **Finished items are deleted** in the commit that finishes them, and that commit names the number. Git keeps the history. Lasting knowledge goes into `design.md`.
4. **Review after each milestone, or when Next has fewer than three items:** empty the inbox, check whether each item is still true, merge duplicates, delete what no longer matters, sort again.
5. **Numbers stay the same** when items move, and are never reused. Next free number: 42.

Order of importance: possible data loss, security, what the current milestone needs, everything else.

## Inbox

## Now

Nothing in progress.

## Next

### 1. Read files in parts

- **Why:** opening a movie downloads all of it first. At 1 MB/s, a 10 GB file takes almost 3 hours.
- **Done when:** a movie starts and can be skipped through without a complete download, every part is checked against the checksum, and the simulator covers partly downloaded files, including crashes.
- **See:** `design.md`, sections 4 and 6 (Checksums and partial transfers)

### 2. Limit the cache

- **Why:** every opened file stays on the laptop forever, so its disk fills up.
- **Done when:** a size limit and a minimum of free space are kept, files not used for longest go first, and pending changes are never removed, also in the simulator.
- **Needs:** 1

### 3. Version for protocol and stored data

- **Why:** clients and server won't always be updated together, but the protocol has no version yet. Stored data has one and is refused with a clear message if it doesn't fit, but it can't be upgraded.
- **Done when:** client and server that don't fit together say so clearly and change nothing, and there is a tested way to upgrade stored data.

### 4. Make the first file list smaller

- **Why:** estimated 300 MB for 3 million files, about 5 minutes at 1 MB/s. The target is 3 minutes.
- **Done when:** measured at 1 MB/s, the list is complete within 3 minutes. Planned: compression, and checksums only when needed.
- **Note:** changes the protocol

### 5. Open folders quickly while the list is loading

- **Why:** in the last measurement, one folder took 2.3 s, although the target is 1 s. Another took 0.1 s. The cause is unknown.
- **Done when:** the cause is known, and any folder of up to 10,000 files opens within 1 s during the first list.

### 6. Automatic checks

- **Why:** formatting, Clippy and tests only run when someone remembers them.
- **Done when:** one command runs everything quick, and another the long simulations. Try `cargo-nextest` for this.

### 7. Explain the simulator and the protocol

- **Why:** both are hard to understand from the code alone, and you asked how they work.
- **Done when:** `design.md` explains each with one worked example.

## Later

### Milestone 1: read-only folder

- **8. "Always keep here"** for folders, downloaded ahead and usable offline.
- **9. Switch between local and remote connection** without interrupting open files.
- **10. Normal mount on a desktop.** So far only tested in an isolated environment.
- **11. Prevent accidental mass downloads** by search indexers and thumbnails.

### Milestone 2: pending changes

- **12. Encrypted connection.** Required before the server is reachable from another machine.
- **13. Upload only changed parts** of large files.
- **14. Priorities:** opened files before bulk transfers.
- **15. Server restored from a backup.** It is detected, but the clients can't send missing changes again yet.
- **16. Upload files that stay open for a long time.** Currently they wait until they are closed.
- **17. Copy in millions of files at once.** Pending changes are kept in memory, so this may need too much.
- **18. Faster copying of many small files.** 10,000 files take about 16 s, a plain disk needs 0.7 s.
- **19. Fast moving and copying inside the folder.** Copies could reuse the content instead of reading and storing it again.
- **20. Bad connections with real processes:** delay, lost packets, 1 MB/s. So far mostly simulated.
- **21. Config file and proper command line**, e.g. with `clap`.
- **22. Symbolic links, hard links, extended attributes, permissions.** Decide what to support; at least symbolic links are common.

### Milestone 3: users, sharing, old versions

- **23. Users and permissions.** Currently every device sees and may change everything.
- **24. Share folders** with chosen users, without an admin.
- **25. List and restore old versions and deleted files.**
- **26. Clean up unused content on the server.** Dangerous, see `design.md`, section 6. Until then, nothing is deleted.
- **27. Storage limits per user.**
- **28. Readable folder tree** for recovery without our software.
- **29. Alerts on mass changes.**

### Milestone 4: web access

- **30. Web interface** that works on phones.
- **31. Public links** with password and expiry date.
- **32. Thumbnails** made by the server.

### Milestone 5: trial

- **33. Installation, updates and monitoring** of client and server as services.
- **34. Separate backup**, including a tested restore.

### Any time

- **35. Regular mutation testing.** Planted bugs showed several gaps in the tests, but were planted by hand. Try `cargo-mutants`.
- **36. Profiling and multithreading.** Measure first where time is spent, e.g. for 18.
- **37. Review how we use SQLite** against current recommendations: settings, indexes, queries.
- **38. A folder with 250,000 entries takes 0.65 s to list.** Probably rare.

## Ideas

- **39. `turmoil`** to simulate the network with the real client and server code. Would it find more than our simulator and 20?
- **40. OAuth** or another external login. Is it worth it for five users?
- **41. Per-folder cache rules**, e.g. "remove movies after one day".

## Questions for Daniel

Open decisions are in `design.md`, section 11, and `requirements.md`, section 8. The next one needed is how long to keep old versions, before 25 and 26.
