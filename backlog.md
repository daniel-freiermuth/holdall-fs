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
5. **Numbers stay the same** when items move, and are never reused. Next free number: 50.

Order of importance: possible data loss, security, what the current milestone needs, everything else.

## Inbox

## Now

Nothing in progress.

## Next

### 5. Open folders quickly while the list is loading

- **Why:** at 1 MB/s, one folder took 7.5 s in the last measurement, although the target is 1 s. Others took 0.1 to 0.9 s.
- **Probable cause:** to find one name, the client first loads the complete folder it is in, here with 250,000 entries. Asking the server for a single name would avoid that.
- **Done when:** the cause is confirmed, and any folder of up to 10,000 files opens within 1 s during the first list, at 1 MB/s and with a very large parent folder.

### 6. Automatic checks and coding standard

- **Why:** formatting, Clippy and tests only run when someone remembers them, and only Clippy's default rules are used.
- **Done when:** one command runs everything quick, and another the long simulations. Try `cargo-nextest` for this. Go through Clippy's stricter rules and turn on those that find real problems.

### 7. Documentation, starting with the simulator and the protocol

- **Why:** both are hard to understand from the code alone, and you asked how they work.
- **Done when:** `design.md` explains each with one worked example, and a `README.md` says what this is and how to build, run and test it.

## Later

### Milestone 1: read-only folder

- **8. "Always keep here"** for folders, downloaded ahead and usable offline.
- **9. Switch between local and remote connection** without interrupting open files.
- **10. Normal mount on a desktop.** So far only tested in an isolated environment.
- **11. Prevent accidental mass downloads** by search indexers and thumbnails.

### Milestone 2: pending changes

- **12. Encrypted connection.** Required before the server is reachable from another machine.
- **13. Upload only changed parts** of large files.
- **14. Priorities:** opened files before bulk transfers. Also for parts read ahead: at 1 MB/s, opening another file right after playing a movie took 2 s.
- **15. Server restored from a backup.** It is detected, but the clients can't send missing changes again yet.
- **16. Upload files that stay open for a long time.** Currently they wait until they are closed.
- **17. Copy in millions of files at once.** Pending changes are kept in memory, so this may need too much.
- **18. Faster copying of many small files.** 10,000 files take about 16 s, a plain disk needs 0.7 s.
- **19. Instant moving and copying inside the folder.** Moving already is, except between shared folders later. Copies could reuse the content instead of reading and storing it again.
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

- **46. Versions of the programs themselves.** Protocol and databases have their own numbers. Still open: numbers for client and server, the layout of the content folders, and what may be combined with what.
- **44. Old database copies** are kept after every upgrade and never removed. Remove them once the new version has worked for a while.
- **33. Installation, updates and monitoring** of client and server as services.
- **34. Separate backup**, including a tested restore.

### Any time

- **35. Regular mutation testing.** Planted bugs showed several gaps in the tests, but were planted by hand. Try `cargo-mutants`. It must restore the source even if a test hangs.
- **36. Profiling and multithreading.** Measure first where time is spent, e.g. for 18.
- **42. Damaged content on the server** is noticed when it is read, but only written to the log. It should be reported, and restored from the backup or a client that has it.
- **43. Reading on a full disk.** If pending changes fill the disk, uploaded files larger than about 4 MB can't be opened until there is space. They could be read without storing them.
- **37. Review how we use SQLite** against current recommendations: settings, indexes, queries.
- **49. Use waiting times during the first list.** At 1 MB/s it takes 165 s, of which only 128 s are the transfer. The client could ask for the next block while it stores the last one.
- **38. A folder with 250,000 entries takes 0.65 s to list.** Probably rare.

## Ideas

- **39. `turmoil`** to simulate the network with the real client and server code. Would it find more than our simulator and 20?
- **40. OAuth** or another external login. Is it worth it for five users?
- **45. Server also accepts the previous protocol**, so clients can be updated a bit later. Until they are, they can't open files that aren't cached. Worth it before the trial or with a phone app, not while the protocol still changes often.
- **47. WebDAV or SFTP** as an additional access for phones and other programs. Not a replacement for our protocol: neither has pending changes, change lists or conflict checks. WebDAV could spare us a phone app.
- **48. Other storage than a local disk**, e.g. S3. The core already reaches storage only through an interface; the server's content files don't yet. Needs a reason first.
- **41. Per-folder cache rules**, e.g. "remove movies after one day".

## Questions for Daniel

Open decisions are in `design.md`, section 11, and `requirements.md`, section 8. The next one needed is how long to keep old versions, before 25 and 26.
